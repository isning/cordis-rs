//! Fail-closed runtime permission engine, SSRF/path confinement guards, and
//! host-owned policy interner for Cordis plugins.
//!
//! Precedence order during policy compilation is strictly:
//! `deny > allow > lock > preset` (`Restricted` / `Standard` / `Trusted`).
//!
//! All pure contract DTOs and validators are re-exported from
//! [`cordis_permissions_contract`] as a single source of truth.

#![warn(missing_docs)]

#[cfg(not(verus))]
pub use cordis_permissions_contract::{
    CallerContext, current_caller_context, with_caller_context, with_optional_caller_context,
};

#[cfg(verus)]
use vstd::prelude::*;

// ============================================================================
// Layer 0 Formally Verified Permission Lattice & Upgrade Cores
// ============================================================================

#[cfg(verus)]
verus! {

/// Helper byte-slice equality with biconditional sequence postcondition.
fn slice_bytes_eq(a: &[u8], b: &[u8]) -> (eq: bool)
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

/// Helper colon-boundary byte-prefix matcher (`prefix.len() < full.len()`,
/// `full[prefix.len()] == b':'`, and `full[..prefix.len()] == prefix`).
fn slice_is_colon_ancestor(prefix: &[u8], full: &[u8]) -> (is_anc: bool)
    ensures
        is_anc <==> spec_is_colon_ancestor(prefix@, full@),
{
    let plen = prefix.len();
    if plen >= full.len() {
        return false;
    }
    if full[plen] != b':' {
        return false;
    }
    let mut i: usize = 0;
    while i < plen
        invariant
            0 <= i <= plen,
            plen == prefix@.len(),
            plen < full@.len(),
            full@[plen as int] == b':',
            forall|k: int| 0 <= k < i ==> full@[k] == prefix@[k],
        decreases plen - i,
    {
        if full[i] != prefix[i] {
            assert(full@[i as int] != prefix@[i as int]);
            assert(full@.subrange(0, plen as int)[i as int] != prefix@[i as int]);
            return false;
        }
        i += 1;
    }
    assert(full@.subrange(0, plen as int) =~= prefix@);
    true
}

/// Mathematical colon-boundary ancestor specification on byte sequences.
pub open spec fn spec_is_colon_ancestor(prefix: Seq<u8>, full: Seq<u8>) -> bool {
    prefix.len() < full.len()
        && full[prefix.len() as int] == b':'
        && full.subrange(0, prefix.len() as int) == prefix
}

/// Canonical byte sequence for `"fs:read"`.
pub open spec fn spec_fs_read_seq() -> Seq<u8> {
    seq![b'f', b's', b':', b'r', b'e', b'a', b'd']
}

/// Canonical byte sequence for `"fs:write"`.
pub open spec fn spec_fs_write_seq() -> Seq<u8> {
    seq![b'f', b's', b':', b'w', b'r', b'i', b't', b'e']
}

/// Canonical byte sequence for `"net:connect"`.
pub open spec fn spec_net_connect_seq() -> Seq<u8> {
    seq![b'n', b'e', b't', b':', b'c', b'o', b'n', b'n', b'e', b'c', b't']
}

/// Canonical byte sequence for `"net:http"`.
pub open spec fn spec_net_http_seq() -> Seq<u8> {
    seq![b'n', b'e', b't', b':', b'h', b't', b't', b'p']
}

/// Canonical byte sequence for `"net:https"`.
pub open spec fn spec_net_https_seq() -> Seq<u8> {
    seq![b'n', b'e', b't', b':', b'h', b't', b't', b'p', b's']
}

/// Mathematical permission-denial lattice dominance relation:
/// `rule` dominates `candidate` iff `rule == candidate`, `rule` is a `':'`-delimited
/// ancestor prefix of `candidate`, `rule == "fs:read"` dominating `"fs:write[:*]"`,
/// or `rule == "net:connect"` dominating `"net:http[:*]"` / `"net:https[:*]"`.
pub open spec fn spec_permission_dominates_bytes(rule: Seq<u8>, candidate: Seq<u8>) -> bool {
    rule == candidate
        || spec_is_colon_ancestor(rule, candidate)
        || (rule == spec_fs_read_seq()
            && (candidate == spec_fs_write_seq()
                || spec_is_colon_ancestor(spec_fs_write_seq(), candidate)))
        || (rule == spec_net_connect_seq()
            && (candidate == spec_net_http_seq()
                || candidate == spec_net_https_seq()
                || spec_is_colon_ancestor(spec_net_http_seq(), candidate)
                || spec_is_colon_ancestor(spec_net_https_seq(), candidate)))
}

/// Reflexivity of the permission lattice dominance order.
pub proof fn lemma_permission_dominates_reflexive(p: Seq<u8>)
    ensures
        spec_permission_dominates_bytes(p, p),
{
}

/// Verified permission-denial lattice dominance core (`rule` dominates `candidate`).
pub fn permission_dominates_bytes(rule: &[u8], candidate: &[u8]) -> (dominates: bool)
    ensures
        dominates <==> spec_permission_dominates_bytes(rule@, candidate@),
{
    let fs_read: &[u8] = &[b'f', b's', b':', b'r', b'e', b'a', b'd'];
    let fs_write: &[u8] = &[b'f', b's', b':', b'w', b'r', b'i', b't', b'e'];
    let net_connect: &[u8] = &[b'n', b'e', b't', b':', b'c', b'o', b'n', b'n', b'e', b'c', b't'];
    let net_http: &[u8] = &[b'n', b'e', b't', b':', b'h', b't', b't', b'p'];
    let net_https: &[u8] = &[b'n', b'e', b't', b':', b'h', b't', b't', b'p', b's'];

    assert(fs_read@ =~= spec_fs_read_seq());
    assert(fs_write@ =~= spec_fs_write_seq());
    assert(net_connect@ =~= spec_net_connect_seq());
    assert(net_http@ =~= spec_net_http_seq());
    assert(net_https@ =~= spec_net_https_seq());

    if slice_bytes_eq(rule, candidate) {
        return true;
    }
    if slice_is_colon_ancestor(rule, candidate) {
        return true;
    }
    if slice_bytes_eq(rule, fs_read)
        && (slice_bytes_eq(candidate, fs_write) || slice_is_colon_ancestor(fs_write, candidate))
    {
        return true;
    }
    if slice_bytes_eq(rule, net_connect)
        && (slice_bytes_eq(candidate, net_http)
            || slice_bytes_eq(candidate, net_https)
            || slice_is_colon_ancestor(net_http, candidate)
            || slice_is_colon_ancestor(net_https, candidate))
    {
        return true;
    }
    false
}

/// Mathematical specification of port-scoped host rule subsumption:
/// an approved `(approved_host, approved_port)` subsumes `(requested_host, requested_port)`
/// iff canonical host bytes match and `approved_port` is either portless (`None`, all ports)
/// or equal to `requested_port`.
pub open spec fn spec_host_port_subsumes_bytes(
    approved_host: Seq<u8>,
    approved_port: Option<u16>,
    requested_host: Seq<u8>,
    requested_port: Option<u16>,
) -> bool {
    approved_host == requested_host
        && (approved_port is None || approved_port == requested_port)
}

/// Concrete runtime host:port request acceptance predicate under a rule `(host, port)`.
pub open spec fn spec_host_rule_allows_target(
    rule_host: Seq<u8>,
    rule_port: Option<u16>,
    target_host: Seq<u8>,
    target_port: Option<u16>,
) -> bool {
    rule_host == target_host && (rule_port is None || rule_port == target_port)
}

/// Soundness & completeness theorem for port-scoped host `diff_upgrade` subsumption:
/// `approved` subsumes `requested` if and only if every target accepted by `requested`
/// is also accepted by `approved`.
pub proof fn lemma_host_port_subsumption_iff_semantic_implication(
    approved_host: Seq<u8>,
    approved_port: Option<u16>,
    requested_host: Seq<u8>,
    requested_port: Option<u16>,
)
    ensures
        spec_host_port_subsumes_bytes(approved_host, approved_port, requested_host, requested_port)
            <==> (forall|th: Seq<u8>, tp: Option<u16>|
                #![trigger spec_host_rule_allows_target(requested_host, requested_port, th, tp)]
                spec_host_rule_allows_target(requested_host, requested_port, th, tp)
                    ==> spec_host_rule_allows_target(approved_host, approved_port, th, tp)),
{
    if !spec_host_port_subsumes_bytes(approved_host, approved_port, requested_host, requested_port)
    {
        let witness_port: Option<u16> = match requested_port {
            Some(rp) => Some(rp),
            None => match approved_port {
                Some(ap) => {
                    let alt: u16 = if ap == 443 { 80 } else { 443 };
                    Some(alt)
                }
                None => Some(443u16),
            },
        };
        assert(spec_host_rule_allows_target(
            requested_host,
            requested_port,
            requested_host,
            witness_port,
        ));
        assert(!spec_host_rule_allows_target(
            approved_host,
            approved_port,
            requested_host,
            witness_port,
        ));
    }
}

/// Verified port-scoped host rule subsumption core shared across `PermissionLockfile::diff_upgrade`,
/// `diff_lock_entries`, and `PermissionGrant::diff_upgrade`.
pub fn host_port_subsumes_bytes(
    approved_host: &[u8],
    approved_port: Option<u16>,
    requested_host: &[u8],
    requested_port: Option<u16>,
) -> (subsumes: bool)
    ensures
        subsumes <==> spec_host_port_subsumes_bytes(
            approved_host@,
            approved_port,
            requested_host@,
            requested_port,
        ),
{
    if !slice_bytes_eq(approved_host, requested_host) {
        return false;
    }
    match approved_port {
        None => true,
        Some(ap) => match requested_port {
            Some(rp) => ap == rp,
            None => false,
        },
    }
}

/// Mathematical specification of `diff_upgrade` reapproval escalation detection across all
/// 6 capability dimensions (permissions, hosts, env, paths, outbound private IPs, inbound private listen).
pub open spec fn spec_upgrade_requires_reapproval(
    unsubsumed_perms: usize,
    unsubsumed_hosts: usize,
    unsubsumed_env: usize,
    unsubsumed_paths: usize,
    escalated_private_ips: bool,
    escalated_private_listen: bool,
) -> bool {
    unsubsumed_perms > 0
        || unsubsumed_hosts > 0
        || unsubsumed_env > 0
        || unsubsumed_paths > 0
        || escalated_private_ips
        || escalated_private_listen
}

/// Verified 6-dimension `diff_upgrade` reapproval escalation decision core.
pub fn upgrade_requires_reapproval_core(
    unsubsumed_perms: usize,
    unsubsumed_hosts: usize,
    unsubsumed_env: usize,
    unsubsumed_paths: usize,
    escalated_private_ips: bool,
    escalated_private_listen: bool,
) -> (requires: bool)
    ensures
        requires <==> spec_upgrade_requires_reapproval(
            unsubsumed_perms,
            unsubsumed_hosts,
            unsubsumed_env,
            unsubsumed_paths,
            escalated_private_ips,
            escalated_private_listen,
        ),
{
    unsubsumed_perms != 0
        || unsubsumed_hosts != 0
        || unsubsumed_env != 0
        || unsubsumed_paths != 0
        || escalated_private_ips
        || escalated_private_listen
}

} // verus!

// ============================================================================
// Production Runtime Engine (`#[cfg(not(verus))]`)
// ============================================================================

#[cfg(not(verus))]
use std::borrow::Cow;
#[cfg(not(verus))]
use std::cell::Cell;
#[cfg(not(verus))]
use std::collections::hash_map::DefaultHasher;
#[cfg(not(verus))]
use std::collections::{BTreeMap, BTreeSet, HashMap};
#[cfg(not(verus))]
use std::hash::{Hash, Hasher};
#[cfg(not(verus))]
use std::io::Write as _;
#[cfg(not(verus))]
use std::net::{IpAddr, Ipv6Addr};
#[cfg(not(verus))]
use std::path::{Component, Path, PathBuf};
#[cfg(not(verus))]
use std::sync::{Arc, OnceLock, Weak};

#[cfg(not(verus))]
use parking_lot::Mutex;
#[cfg(not(verus))]
use serde::{Deserialize, Serialize};
#[cfg(not(verus))]
use thiserror::Error;

#[cfg(not(verus))]
pub use cordis_permissions_contract::*;

// ------------------------------------------------------------------------
// Production Mirrors of Pure Cores
// ------------------------------------------------------------------------

#[inline]
#[cfg(not(verus))]
fn bytes_is_colon_ancestor(prefix: &[u8], full: &[u8]) -> bool {
    full.strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with(b":"))
}

/// Production mirror of `` `permission_dominates_bytes`:
/// returns `true` iff `rule` dominates `candidate` in the denial lattice.
#[must_use]
#[cfg(not(verus))]
pub fn permission_dominates_bytes(rule: &[u8], candidate: &[u8]) -> bool {
    if rule == candidate || bytes_is_colon_ancestor(rule, candidate) {
        return true;
    }
    if rule == b"fs:read"
        && (candidate == b"fs:write" || bytes_is_colon_ancestor(b"fs:write", candidate))
    {
        return true;
    }
    if rule == b"net:connect"
        && (candidate == b"net:http"
            || candidate == b"net:https"
            || bytes_is_colon_ancestor(b"net:http", candidate)
            || bytes_is_colon_ancestor(b"net:https", candidate))
    {
        return true;
    }
    false
}

/// Production mirror of `` `host_port_subsumes_bytes`:
/// returns `true` iff `(approved_host, approved_port)` covers `(requested_host, requested_port)`.
#[must_use]
#[cfg(not(verus))]
pub fn host_port_subsumes_bytes(
    approved_host: &[u8],
    approved_port: Option<u16>,
    requested_host: &[u8],
    requested_port: Option<u16>,
) -> bool {
    approved_host == requested_host && (approved_port.is_none() || approved_port == requested_port)
}

/// Production mirror of `` `upgrade_requires_reapproval_core`.
#[must_use]
#[cfg(not(verus))]
pub const fn upgrade_requires_reapproval_core(
    unsubsumed_perms: usize,
    unsubsumed_hosts: usize,
    unsubsumed_env: usize,
    unsubsumed_paths: usize,
    escalated_private_ips: bool,
    escalated_private_listen: bool,
) -> bool {
    unsubsumed_perms != 0
        || unsubsumed_hosts != 0
        || unsubsumed_env != 0
        || unsubsumed_paths != 0
        || escalated_private_ips
        || escalated_private_listen
}

/// `O(depth * log N)` zero-allocation denial-set lattice probe.
///
/// Checks exact match, `':'`-delimited ancestor prefixes, `fs:read => fs:write`,
/// and `net:connect => net:{http,https}` without scanning `denied` linearly.
#[must_use]
#[cfg(not(verus))]
pub fn is_permission_denied_in_set(denied: &BTreeSet<String>, canon: &str) -> bool {
    if denied.is_empty() {
        return false;
    }
    if denied.contains(canon) {
        return true;
    }
    for (idx, b) in canon.bytes().enumerate() {
        if b == b':' && denied.contains(&canon[..idx]) {
            return true;
        }
    }
    let base = match canon.match_indices(':').nth(1) {
        Some((idx, _)) => &canon[..idx],
        None => canon,
    };
    if base == "fs:write" && denied.contains("fs:read") {
        return true;
    }
    matches!(base, "net:http" | "net:https") && denied.contains("net:connect")
}

// ------------------------------------------------------------------------
// Policy, Lockfile & Upgrade Diff DTOs
// ------------------------------------------------------------------------

/// Security preset governing the default capability baseline for a plugin.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[cfg(not(verus))]
pub enum PermissionPreset {
    /// Zero-trust default: scoped container dirs only; no network, no host FS, no env.
    #[default]
    Restricted,
    /// Grants IPC service calls/provides and event emit/subscribe; still denies
    /// network, host FS, env, and subprocesses unless explicitly allowed.
    Standard,
    /// Grants IPC, outbound HTTPS, and manifest-declared `required` permissions
    /// (excluding concrete `sys:exec:<target>` and `net:listen:<target>` targets
    /// which always require explicit lockfile or `policy.allow` approval).
    Trusted,
}

/// Operator-supplied runtime policy configuration for a plugin.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg(not(verus))]
pub struct PermissionPolicyConfig {
    /// Baseline preset (`Restricted` by default).
    #[serde(default)]
    pub preset: PermissionPreset,
    /// Explicitly allowed permission IDs (overrides lock & preset).
    #[serde(default)]
    pub allow: BTreeSet<String>,
    /// Explicitly denied permission IDs (highest precedence — strips any grant).
    #[serde(default)]
    pub deny: BTreeSet<String>,
    /// Explicitly allowed outbound network hosts (`host` or `host:port`).
    #[serde(default)]
    pub allow_hosts: BTreeSet<String>,
    /// Explicitly denied outbound network hosts (`host` or `host:port`).
    #[serde(default)]
    pub deny_hosts: BTreeSet<String>,
    /// Explicitly allowed environment variable names.
    #[serde(default)]
    pub allow_env: BTreeSet<String>,
    /// Explicitly allowed host filesystem root rules beyond `container_dirs`.
    #[serde(default)]
    pub allow_paths: BTreeSet<FsScopeRule>,
    /// Allows private/loopback/link-local IPs for outbound `net:connect`.
    #[serde(default)]
    pub allow_private_net: bool,
    /// Allows private/loopback/link-local IPs for inbound `net:listen`.
    #[serde(default)]
    pub allow_private_listen: bool,
}

/// Approved permission snapshot recorded in a host lockfile for a single plugin.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg(not(verus))]
pub struct PermissionLockEntry {
    /// Canonical plugin ID (required in serialized lockfiles).
    pub plugin_id: String,
    /// Optional content digest (`sha256:<64-lowercase-hex>`) of the approved sealed plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_digest: Option<cordis_permissions_contract::Sha256Digest>,
    /// Approved permission IDs.
    #[serde(default)]
    pub approved_permissions: BTreeSet<String>,
    /// Approved outbound network hosts.
    #[serde(default)]
    pub approved_hosts: BTreeSet<String>,
    /// Approved environment variable names.
    #[serde(default)]
    pub approved_env: BTreeSet<String>,
    /// Approved typed filesystem scope rules (`Read` / `Write`).
    #[serde(default)]
    pub approved_paths: BTreeSet<FsScopeRule>,
    /// Whether outbound private/loopback/metadata IPs were approved.
    #[serde(default)]
    pub allow_private_ips: bool,
    /// Whether inbound private/loopback bind targets were approved.
    #[serde(default)]
    pub allow_private_listen: bool,
}

/// Returns `true` when upgrading from a sealed (`Some(digest)`) lock entry to an
/// unsealed (`None`) entry, which must fail closed and require reapproval.
#[must_use]
#[cfg(not(verus))]
pub fn is_unsealed_downgrade(old: &PermissionLockEntry, new: &PermissionLockEntry) -> bool {
    old.artifact_digest.is_some() && new.artifact_digest.is_none()
}

#[cfg(not(verus))]
fn validate_env_key_syntax(key: &str) -> Result<(), &'static str> {
    if key.is_empty() || key.trim() != key {
        return Err("environment variable name must not be empty or padded with whitespace");
    }
    if key.len() > MAX_IDENTIFIER_BYTES {
        return Err("environment variable name exceeds 256 bytes");
    }
    if key.contains('*') || key.chars().any(|c| c.is_control() || is_bidi_control(c)) {
        return Err("environment variable name contains wildcard, control, or Bidi character");
    }
    Ok(())
}

#[cfg(not(verus))]
fn parse_fs_rule_normalized(
    rule: &FsScopeRule,
    plugin_id: &str,
) -> Result<FsScopeRule, PermissionError> {
    let Some(raw_str) = rule.path.to_str() else {
        return Err(PermissionError::InvalidManifest {
            plugin_id: plugin_id.to_owned(),
            reason: "filesystem scope rule path must be valid UTF-8".to_owned(),
        });
    };
    let parsed =
        FsPathTarget::parse(raw_str).map_err(|reason| PermissionError::InvalidManifest {
            plugin_id: plugin_id.to_owned(),
            reason,
        })?;
    Ok(FsScopeRule {
        mode: rule.mode,
        path: parsed.into_path_buf(),
    })
}

#[cfg(not(verus))]
impl PermissionLockEntry {
    /// Validates all fields of this lockfile entry fail-closed.
    pub fn validate(&self) -> Result<(), PermissionError> {
        validate_plugin_id(&self.plugin_id).map_err(|reason| PermissionError::InvalidManifest {
            plugin_id: self.plugin_id.clone(),
            reason: reason.to_owned(),
        })?;
        for perm in &self.approved_permissions {
            validate_declared_permission_id(perm).map_err(|reason| {
                PermissionError::InvalidManifest {
                    plugin_id: self.plugin_id.clone(),
                    reason,
                }
            })?;
        }
        for host in &self.approved_hosts {
            if host.contains('*') || parse_host_rule(host).is_none() {
                return Err(PermissionError::InvalidManifest {
                    plugin_id: self.plugin_id.clone(),
                    reason: format!("invalid approved_hosts entry '{host}'"),
                });
            }
        }
        for env_key in &self.approved_env {
            validate_env_key_syntax(env_key).map_err(|reason| {
                PermissionError::InvalidManifest {
                    plugin_id: self.plugin_id.clone(),
                    reason: format!("invalid approved_env entry '{env_key}': {reason}"),
                }
            })?;
        }
        for rule in &self.approved_paths {
            parse_fs_rule_normalized(rule, &self.plugin_id)?;
        }
        Ok(())
    }
}

/// Difference between a previously approved permission set and a candidate
/// upgrade, used to detect silent privilege escalation on plugin updates or
/// hot-reload.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg(not(verus))]
pub struct PermissionUpgradeDiff {
    /// Newly added permission IDs.
    pub added_permissions: BTreeSet<String>,
    /// Newly added outbound network hosts.
    pub added_hosts: BTreeSet<String>,
    /// Newly added environment variables.
    pub added_env: BTreeSet<String>,
    /// Newly added filesystem scope rules.
    pub added_paths: BTreeSet<FsScopeRule>,
    /// True if outbound private/loopback IP access escalated from `false` to `true`.
    pub escalated_private_ips: bool,
    /// True if inbound private/loopback listen access escalated from `false` to `true`.
    pub escalated_private_listen: bool,
    /// True if a sealed lock entry (`Some(digest)`) downgraded to unsealed (`None`).
    pub downgraded_to_unsealed: bool,
}

#[cfg(not(verus))]
impl PermissionUpgradeDiff {
    /// Returns `true` if the candidate requests any capability not subsumed
    /// by the previously approved baseline or downgrades from sealed to unsealed.
    #[must_use]
    pub fn requires_reapproval(&self) -> bool {
        self.downgraded_to_unsealed
            || upgrade_requires_reapproval_core(
                self.added_permissions.len(),
                self.added_hosts.len(),
                self.added_env.len(),
                self.added_paths.len(),
                self.escalated_private_ips,
                self.escalated_private_listen,
            )
    }
}

/// Collection of approved [`PermissionLockEntry`] records keyed by plugin ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg(not(verus))]
pub struct PermissionLockfile {
    /// Lockfile schema version (must equal [`PERMISSIONS_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Per-plugin approved entries keyed by canonical plugin ID.
    #[serde(default)]
    pub plugins: BTreeMap<String, PermissionLockEntry>,
}

#[cfg(not(verus))]
impl Default for PermissionLockfile {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(not(verus))]
impl PermissionLockfile {
    /// Creates an empty [`PermissionLockfile`] at [`PERMISSIONS_SCHEMA_VERSION`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            schema_version: PERMISSIONS_SCHEMA_VERSION,
            plugins: BTreeMap::new(),
        }
    }

    /// Validates `schema_version == 1`, non-empty `key == entry.plugin_id`,
    /// and every nested [`PermissionLockEntry`].
    pub fn validate(&self) -> Result<(), PermissionError> {
        if self.schema_version != PERMISSIONS_SCHEMA_VERSION {
            return Err(PermissionError::InvalidManifest {
                plugin_id: "<lockfile>".to_owned(),
                reason: format!(
                    "unsupported permissions lockfile schema_version {} (expected {})",
                    self.schema_version, PERMISSIONS_SCHEMA_VERSION
                ),
            });
        }
        for (key, entry) in &self.plugins {
            validate_plugin_id(key).map_err(|reason| PermissionError::InvalidManifest {
                plugin_id: key.clone(),
                reason: reason.to_owned(),
            })?;
            if entry.plugin_id != *key {
                return Err(PermissionError::InvalidManifest {
                    plugin_id: key.clone(),
                    reason: format!(
                        "lockfile entry for `{key}` has mismatched plugin_id `{}`",
                        entry.plugin_id
                    ),
                });
            }
            entry.validate()?;
        }
        Ok(())
    }

    /// Computes the privilege-escalation diff for `plugin_id` between its
    /// currently locked entry (if any) and `requested`.
    #[must_use]
    pub fn diff_upgrade(
        &self,
        plugin_id: &str,
        requested: &PermissionLockEntry,
    ) -> PermissionUpgradeDiff {
        diff_lock_entries(self.plugins.get(plugin_id), requested)
    }
}

#[cfg(not(verus))]
fn normalize_fs_rule_lossless(rule: &FsScopeRule) -> FsScopeRule {
    rule.path
        .to_str()
        .and_then(|s| FsPathTarget::parse(s).ok())
        .map_or_else(
            || rule.clone(),
            |parsed| FsScopeRule::new(rule.mode, parsed.into_path_buf()),
        )
}

#[cfg(not(verus))]
fn approved_hosts_subsume(approved_hosts: &BTreeSet<String>, req_host: &str) -> bool {
    if approved_hosts.contains(req_host) {
        return true;
    }
    let Some((req_bare, req_port)) = parse_host_rule(req_host) else {
        return false;
    };
    approved_hosts.iter().any(|app| {
        parse_host_rule(app).is_some_and(|(app_bare, app_port)| {
            host_port_subsumes_bytes(app_bare.as_bytes(), app_port, req_bare.as_bytes(), req_port)
        })
    })
}

#[cfg(not(verus))]
fn approved_permissions_subsume(
    approved_perms: &BTreeSet<String>,
    req_perm: &str,
    approved_paths: &BTreeSet<FsScopeRule>,
    approved_hosts: &BTreeSet<String>,
) -> bool {
    if approved_perms.contains(req_perm) {
        return true;
    }
    if req_perm == "fs:read" && (approved_perms.contains("fs:write") || !approved_paths.is_empty())
    {
        return true;
    }
    if req_perm == "net:connect" && !approved_hosts.is_empty() {
        return true;
    }
    if req_perm.starts_with("sys:exec:") && approved_perms.contains("sys:exec") {
        return true;
    }
    if let Some(req_listen) = req_perm.strip_prefix("net:listen:") {
        let Some((req_bare, req_port)) = parse_host_rule(req_listen) else {
            return false;
        };
        return approved_perms.iter().any(|app| {
            app.strip_prefix("net:listen:").is_some_and(|app_listen| {
                parse_host_rule(app_listen).is_some_and(|(app_bare, app_port)| {
                    host_port_subsumes_bytes(
                        app_bare.as_bytes(),
                        app_port,
                        req_bare.as_bytes(),
                        req_port,
                    )
                })
            })
        });
    }
    false
}

#[cfg(not(verus))]
fn approved_paths_subsume(approved_paths: &BTreeSet<FsScopeRule>, req_rule: &FsScopeRule) -> bool {
    if approved_paths.contains(req_rule) {
        return true;
    }
    req_rule.mode == FsAccessMode::Read
        && approved_paths.contains(&FsScopeRule::write(req_rule.path.clone()))
}

/// Computes the privilege-escalation diff between an optional previous
/// [`PermissionLockEntry`] and a `requested` entry using port-scoped host
/// subsumption (`host_port_subsumes_bytes`).
#[must_use]
#[cfg(not(verus))]
pub fn diff_lock_entries(
    previous: Option<&PermissionLockEntry>,
    requested: &PermissionLockEntry,
) -> PermissionUpgradeDiff {
    let req_perms: BTreeSet<String> = requested
        .approved_permissions
        .iter()
        .map(|p| normalize_permission_id(p))
        .collect();
    let req_hosts: BTreeSet<String> = requested
        .approved_hosts
        .iter()
        .map(|h| normalize_host(h))
        .collect();
    let req_paths: BTreeSet<FsScopeRule> = requested
        .approved_paths
        .iter()
        .map(normalize_fs_rule_lossless)
        .collect();

    let Some(prev) = previous else {
        return PermissionUpgradeDiff {
            added_permissions: req_perms,
            added_hosts: req_hosts,
            added_env: requested.approved_env.clone(),
            added_paths: req_paths,
            escalated_private_ips: requested.allow_private_ips,
            escalated_private_listen: requested.allow_private_listen,
            downgraded_to_unsealed: false,
        };
    };

    let prev_perms: BTreeSet<String> = prev
        .approved_permissions
        .iter()
        .map(|p| normalize_permission_id(p))
        .collect();
    let prev_hosts: BTreeSet<String> = prev
        .approved_hosts
        .iter()
        .map(|h| normalize_host(h))
        .collect();
    let prev_paths: BTreeSet<FsScopeRule> = prev
        .approved_paths
        .iter()
        .map(normalize_fs_rule_lossless)
        .collect();

    let added_permissions = req_perms
        .into_iter()
        .filter(|p| !approved_permissions_subsume(&prev_perms, p, &prev_paths, &prev_hosts))
        .collect();
    let added_hosts = req_hosts
        .into_iter()
        .filter(|h| !approved_hosts_subsume(&prev_hosts, h))
        .collect();
    let added_env = requested
        .approved_env
        .difference(&prev.approved_env)
        .cloned()
        .collect();
    let added_paths = req_paths
        .into_iter()
        .filter(|r| !approved_paths_subsume(&prev_paths, r))
        .collect();

    PermissionUpgradeDiff {
        added_permissions,
        added_hosts,
        added_env,
        added_paths,
        escalated_private_ips: !prev.allow_private_ips && requested.allow_private_ips,
        escalated_private_listen: !prev.allow_private_listen && requested.allow_private_listen,
        downgraded_to_unsealed: is_unsealed_downgrade(prev, requested),
    }
}

/// Builds and validates a canonical [`PermissionLockEntry`] from manifest
/// `entitlements`, covering both `required` and `optional` declarations.
#[cfg(not(verus))]
pub fn lock_entry_from_entitlements(
    plugin_id: impl Into<String>,
    artifact_digest: Option<cordis_permissions_contract::Sha256Digest>,
    entitlements: &PermissionEntitlements,
) -> Result<PermissionLockEntry, PermissionError> {
    let plugin_id = plugin_id.into();
    validate_plugin_id(&plugin_id).map_err(|reason| PermissionError::InvalidManifest {
        plugin_id: plugin_id.clone(),
        reason: reason.to_owned(),
    })?;
    entitlements
        .validate(&plugin_id)
        .map_err(|reason| PermissionError::InvalidManifest {
            plugin_id: plugin_id.clone(),
            reason,
        })?;

    let mut entry = PermissionLockEntry {
        plugin_id: plugin_id.clone(),
        artifact_digest,
        ..Default::default()
    };

    for req in entitlements
        .required
        .iter()
        .chain(entitlements.optional.iter())
    {
        match req {
            PermissionRequirement::NetConnect {
                targets,
                allow_private_ips,
                ..
            } => {
                entry.approved_permissions.insert("net:connect".to_owned());
                for target in targets {
                    entry.approved_hosts.insert(normalize_host(target));
                }
                if *allow_private_ips {
                    entry.allow_private_ips = true;
                }
            }
            PermissionRequirement::NetListen { targets, .. } => {
                entry.approved_permissions.insert("net:listen".to_owned());
                for target in targets {
                    let norm = normalize_host(target);
                    if let Some((bare_host, _)) = parse_host_rule(&norm)
                        && (is_private_hostname(&bare_host)
                            || bare_host.parse::<IpAddr>().is_ok_and(is_non_public_ip))
                    {
                        entry.allow_private_listen = true;
                    }
                    entry
                        .approved_permissions
                        .insert(format!("net:listen:{norm}"));
                }
            }
            PermissionRequirement::EnvRead { targets, .. } => {
                entry.approved_permissions.insert("env:read".to_owned());
                for target in targets {
                    entry.approved_env.insert(target.trim().to_owned());
                }
            }
            PermissionRequirement::FsRead { targets, .. } => {
                entry.approved_permissions.insert("fs:read".to_owned());
                for target in targets {
                    let parsed = FsPathTarget::parse(target)
                        .expect("validated by PermissionEntitlements::validate");
                    entry
                        .approved_paths
                        .insert(FsScopeRule::read(parsed.into_path_buf()));
                }
            }
            PermissionRequirement::FsWrite { targets, .. } => {
                entry.approved_permissions.insert("fs:write".to_owned());
                for target in targets {
                    let parsed = FsPathTarget::parse(target)
                        .expect("validated by PermissionEntitlements::validate");
                    entry
                        .approved_paths
                        .insert(FsScopeRule::write(parsed.into_path_buf()));
                }
            }
            PermissionRequirement::SysExec { targets, .. } => {
                for target in targets {
                    entry
                        .approved_permissions
                        .insert(format!("sys:exec:{}", target.trim()));
                }
            }
            PermissionRequirement::Custom { targets, .. } => {
                for target in targets {
                    entry
                        .approved_permissions
                        .insert(normalize_permission_id(target));
                }
            }
        }
    }

    entry.validate()?;
    Ok(entry)
}

/// Structured error returned when a permission check fails or manifest
/// entitlements violate security invariants.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[cfg(not(verus))]
pub enum PermissionError {
    /// Invalid plugin ID, lockfile, policy rule, or entitlement manifest.
    #[error("invalid permission manifest for `{plugin_id}`: {reason}")]
    InvalidManifest {
        /// Plugin ID being validated.
        plugin_id: String,
        /// Validation failure detail.
        reason: String,
    },
    /// Runtime access denied by sandbox policy.
    #[error("permission denied for `{plugin_id}` on `{permission}` ({resource}): {reason}")]
    Denied {
        /// Plugin ID attempting the operation.
        plugin_id: String,
        /// Permission identifier (e.g. `net:https`, `net:http`, `fs:read`, `db.sqlite:write`).
        permission: String,
        /// Target resource (host, path, env var, module specifier).
        resource: String,
        /// Human-readable denial reason.
        reason: String,
    },
}

/// Verified, canonicalized filesystem path and the pre-normalized confinement
/// root that authorized the access.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg(not(verus))]
pub struct CheckedFsPath {
    /// Canonicalized target path after symlink and `..` resolution.
    pub resolved: PathBuf,
    /// Pre-normalized container directory or allowed host root that matched `resolved`.
    pub matched_root: PathBuf,
}

// ------------------------------------------------------------------------
// `O(1)` Zero-Allocation `CompiledHostRuleSet` & `SharedPermissionRules`
// ------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg(not(verus))]
struct HostPortBucket {
    all_ports: bool,
    ports: Vec<u16>,
}

#[cfg(not(verus))]
impl HostPortBucket {
    fn insert(&mut self, port: Option<u16>) {
        match port {
            None => {
                self.all_ports = true;
                self.ports.clear();
            }
            Some(p) => {
                if !self.all_ports
                    && let Err(idx) = self.ports.binary_search(&p)
                {
                    self.ports.insert(idx, p);
                }
            }
        }
    }

    #[inline]
    fn matches_allow(&self, cand_port: Option<u16>) -> bool {
        if self.all_ports {
            return true;
        }
        match cand_port {
            Some(cp) => self.ports.binary_search(&cp).is_ok(),
            None => false,
        }
    }

    #[inline]
    fn matches_deny(&self, cand_port: Option<u16>) -> bool {
        if self.all_ports {
            return true;
        }
        match cand_port {
            None => !self.ports.is_empty(),
            Some(cp) => self.ports.binary_search(&cp).is_ok(),
        }
    }

    fn has_unblocked_port(&self, ip: IpAddr, denies: &[&CompiledHostRuleSet]) -> bool {
        if self.all_ports {
            denies
                .iter()
                .all(|d| !d.by_ip.get(&ip).is_some_and(|db| db.all_ports))
        } else {
            self.ports
                .iter()
                .any(|&p| denies.iter().all(|d| !d.matches_ip_deny(ip, Some(p))))
        }
    }
}

/// `O(1)` hash-indexed host & IP rule matcher eliminating linear scans and
/// heap allocations on hot network and WASI socket checks.
#[derive(Clone, Debug, Default)]
#[cfg(not(verus))]
pub struct CompiledHostRuleSet {
    by_host: HashMap<Box<str>, HostPortBucket>,
    by_ip: HashMap<IpAddr, HostPortBucket>,
}

#[cfg(not(verus))]
impl CompiledHostRuleSet {
    fn compile<'a>(
        plugin_id: &str,
        field_label: &str,
        rules: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, PermissionError> {
        let mut by_host: HashMap<Box<str>, HostPortBucket> = HashMap::new();
        let mut by_ip: HashMap<IpAddr, HostPortBucket> = HashMap::new();
        for raw in rules {
            if raw.contains('*') {
                return Err(PermissionError::InvalidManifest {
                    plugin_id: plugin_id.to_owned(),
                    reason: format!("wildcard host rule '{raw}' is forbidden in {field_label}"),
                });
            }
            let Some((host, port)) = parse_host_rule(raw) else {
                return Err(PermissionError::InvalidManifest {
                    plugin_id: plugin_id.to_owned(),
                    reason: format!("malformed host rule '{raw}' in {field_label}"),
                });
            };
            if let Ok(ip) = host.parse::<IpAddr>() {
                by_ip
                    .entry(canonicalize_ip_addr(ip))
                    .or_default()
                    .insert(port);
            }
            by_host
                .entry(host.into_boxed_str())
                .or_default()
                .insert(port);
        }
        Ok(Self { by_host, by_ip })
    }

    /// Returns `true` if `(bare_host, port)` is permitted by an allow rule in `O(1)`.
    #[inline]
    #[must_use]
    pub fn matches_allow(&self, bare_host: &str, port: Option<u16>) -> bool {
        self.by_host
            .get(bare_host)
            .is_some_and(|b| b.matches_allow(port))
    }

    /// Returns `true` if `(bare_host, port)` is blocked by a deny rule in `O(1)`.
    #[inline]
    #[must_use]
    pub fn matches_deny(&self, bare_host: &str, port: Option<u16>) -> bool {
        self.by_host
            .get(bare_host)
            .is_some_and(|b| b.matches_deny(port))
    }

    /// Returns `true` if `(ip, port)` is permitted by an explicit IP allow rule in `O(1)`.
    #[inline]
    #[must_use]
    pub fn matches_ip_allow(&self, ip: IpAddr, port: Option<u16>) -> bool {
        let canon = canonicalize_ip_addr(ip);
        self.by_ip
            .get(&canon)
            .is_some_and(|b| b.matches_allow(port))
    }

    /// Returns `true` if `(ip, port)` is blocked by an IP deny rule in `O(1)`.
    #[inline]
    #[must_use]
    pub fn matches_ip_deny(&self, ip: IpAddr, port: Option<u16>) -> bool {
        let canon = canonicalize_ip_addr(ip);
        self.by_ip.get(&canon).is_some_and(|b| b.matches_deny(port))
    }
}

#[derive(Clone, Debug, Default)]
#[cfg(not(verus))]
struct CompiledHostRules {
    granted_hosts: CompiledHostRuleSet,
    denied_hosts: CompiledHostRuleSet,
    granted_listen: CompiledHostRuleSet,
    denied_listen: CompiledHostRuleSet,
    has_usable_outbound_ip_grant: bool,
    has_usable_listen_ip_grant: bool,
    resolved_granted_paths: Box<[PathBuf]>,
    resolved_granted_write_paths: Box<[PathBuf]>,
}

#[cfg(not(verus))]
impl CompiledHostRules {
    fn compile(plugin_id: &str, raw: &UncompiledPermissionRules) -> Result<Self, PermissionError> {
        let granted_hosts = CompiledHostRuleSet::compile(
            plugin_id,
            "granted_hosts",
            raw.granted_hosts.iter().map(String::as_str),
        )?;
        let denied_hosts = CompiledHostRuleSet::compile(
            plugin_id,
            "denied_hosts",
            raw.denied_hosts.iter().map(String::as_str),
        )?;
        let granted_listen = CompiledHostRuleSet::compile(
            plugin_id,
            "net:listen",
            raw.granted_permissions
                .iter()
                .filter_map(|p| p.strip_prefix("net:listen:")),
        )?;
        let denied_listen = CompiledHostRuleSet::compile(
            plugin_id,
            "denied net:listen",
            raw.denied_permissions
                .iter()
                .filter_map(|p| p.strip_prefix("net:listen:")),
        )?;

        let has_usable_outbound_ip_grant = granted_hosts.by_ip.iter().any(|(&ip, bucket)| {
            (!is_non_public_ip(ip) || raw.allow_private_net)
                && bucket.has_unblocked_port(ip, &[&denied_hosts])
        });

        let has_usable_listen_ip_grant =
            !is_permission_denied_in_set(&raw.denied_permissions, "net:listen")
                && granted_listen.by_ip.iter().any(|(&ip, bucket)| {
                    (!is_non_public_ip(ip) || raw.allow_private_listen)
                        && bucket.has_unblocked_port(ip, &[&denied_listen, &denied_hosts])
                });

        let mut resolved_granted_paths = Vec::with_capacity(raw.granted_paths.len());
        for p in &raw.granted_paths {
            if p.is_absolute() {
                let resolved = resolve_with_symlink_check(p).map_err(|reason| {
                    PermissionError::InvalidManifest {
                        plugin_id: plugin_id.to_owned(),
                        reason: format!("invalid granted_paths root '{}': {reason}", p.display()),
                    }
                })?;
                resolved_granted_paths.push(resolved);
            }
        }

        let mut resolved_granted_write_paths = Vec::with_capacity(raw.granted_write_paths.len());
        for p in &raw.granted_write_paths {
            if p.is_absolute() {
                let resolved = resolve_with_symlink_check(p).map_err(|reason| {
                    PermissionError::InvalidManifest {
                        plugin_id: plugin_id.to_owned(),
                        reason: format!(
                            "invalid granted_write_paths root '{}': {reason}",
                            p.display()
                        ),
                    }
                })?;
                resolved_granted_write_paths.push(resolved);
            }
        }

        Ok(Self {
            granted_hosts,
            denied_hosts,
            granted_listen,
            denied_listen,
            has_usable_outbound_ip_grant,
            has_usable_listen_ip_grant,
            resolved_granted_paths: resolved_granted_paths.into_boxed_slice(),
            resolved_granted_write_paths: resolved_granted_write_paths.into_boxed_slice(),
        })
    }
}

/// Single-argument input bundle for [`SharedPermissionRules::compile`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg(not(verus))]
pub struct UncompiledPermissionRules {
    /// Active security preset.
    pub preset: PermissionPreset,
    /// Granted canonical permission IDs.
    pub granted_permissions: BTreeSet<String>,
    /// Denied canonical permission IDs (highest precedence).
    pub denied_permissions: BTreeSet<String>,
    /// Granted canonical outbound host/IP rules.
    pub granted_hosts: BTreeSet<String>,
    /// Denied canonical outbound host/IP rules.
    pub denied_hosts: BTreeSet<String>,
    /// Granted environment variable names.
    pub granted_env: BTreeSet<String>,
    /// Granted read-accessible host filesystem roots beyond `container_dirs`.
    pub granted_paths: BTreeSet<PathBuf>,
    /// Granted write-accessible host filesystem roots beyond `container_dirs`.
    pub granted_write_paths: BTreeSet<PathBuf>,
    /// Whether outbound private/loopback/metadata IPs are permitted.
    pub allow_private_net: bool,
    /// Whether inbound private/loopback bind targets are permitted.
    pub allow_private_listen: bool,
}

/// Immutable, deduplicated permission rule profile shared across plugins with
/// identical compiled capabilities.
#[derive(Clone, Debug)]
#[cfg(not(verus))]
pub struct SharedPermissionRules {
    preset: PermissionPreset,
    granted_permissions: BTreeSet<String>,
    denied_permissions: BTreeSet<String>,
    granted_hosts: BTreeSet<String>,
    denied_hosts: BTreeSet<String>,
    granted_env: BTreeSet<String>,
    granted_paths: BTreeSet<PathBuf>,
    granted_write_paths: BTreeSet<PathBuf>,
    allow_private_net: bool,
    allow_private_listen: bool,
    compiled: CompiledHostRules,
}

#[cfg(not(verus))]
impl Default for SharedPermissionRules {
    fn default() -> Self {
        Self {
            preset: PermissionPreset::Restricted,
            granted_permissions: BTreeSet::new(),
            denied_permissions: BTreeSet::new(),
            granted_hosts: BTreeSet::new(),
            denied_hosts: BTreeSet::new(),
            granted_env: BTreeSet::new(),
            granted_paths: BTreeSet::new(),
            granted_write_paths: BTreeSet::new(),
            allow_private_net: false,
            allow_private_listen: false,
            compiled: CompiledHostRules::default(),
        }
    }
}

#[cfg(not(verus))]
impl PartialEq for SharedPermissionRules {
    fn eq(&self, other: &Self) -> bool {
        self.preset == other.preset
            && self.granted_permissions == other.granted_permissions
            && self.denied_permissions == other.denied_permissions
            && self.granted_hosts == other.granted_hosts
            && self.denied_hosts == other.denied_hosts
            && self.granted_env == other.granted_env
            && self.granted_paths == other.granted_paths
            && self.granted_write_paths == other.granted_write_paths
            && self.allow_private_net == other.allow_private_net
            && self.allow_private_listen == other.allow_private_listen
    }
}

#[cfg(not(verus))]
impl Eq for SharedPermissionRules {}

#[cfg(not(verus))]
impl Hash for SharedPermissionRules {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.preset.hash(state);
        self.granted_permissions.hash(state);
        self.denied_permissions.hash(state);
        self.granted_hosts.hash(state);
        self.denied_hosts.hash(state);
        self.granted_env.hash(state);
        self.granted_paths.hash(state);
        self.granted_write_paths.hash(state);
        self.allow_private_net.hash(state);
        self.allow_private_listen.hash(state);
    }
}

#[cfg(not(verus))]
impl SharedPermissionRules {
    /// Compiles an immutable [`SharedPermissionRules`] and its `O(1)` host/IP
    /// and pre-normalized filesystem root indexes from `raw`.
    pub fn compile(raw: UncompiledPermissionRules) -> Result<Self, PermissionError> {
        Self::compile_for_plugin("<rules>", raw)
    }

    fn compile_for_plugin(
        plugin_id: &str,
        raw: UncompiledPermissionRules,
    ) -> Result<Self, PermissionError> {
        let compiled = CompiledHostRules::compile(plugin_id, &raw)?;
        Ok(Self {
            preset: raw.preset,
            granted_permissions: raw.granted_permissions,
            denied_permissions: raw.denied_permissions,
            granted_hosts: raw.granted_hosts,
            denied_hosts: raw.denied_hosts,
            granted_env: raw.granted_env,
            granted_paths: raw.granted_paths,
            granted_write_paths: raw.granted_write_paths,
            allow_private_net: raw.allow_private_net,
            allow_private_listen: raw.allow_private_listen,
            compiled,
        })
    }

    /// Active preset used during compilation.
    #[must_use]
    pub fn preset(&self) -> PermissionPreset {
        self.preset
    }

    /// Granted permission IDs (built-in and custom).
    #[must_use]
    pub fn granted_permissions(&self) -> &BTreeSet<String> {
        &self.granted_permissions
    }

    /// Explicitly denied permission IDs (always override grants).
    #[must_use]
    pub fn denied_permissions(&self) -> &BTreeSet<String> {
        &self.denied_permissions
    }

    /// Granted exact outbound network hosts.
    #[must_use]
    pub fn granted_hosts(&self) -> &BTreeSet<String> {
        &self.granted_hosts
    }

    /// Explicitly denied outbound network hosts.
    #[must_use]
    pub fn denied_hosts(&self) -> &BTreeSet<String> {
        &self.denied_hosts
    }

    /// Granted environment variable names.
    #[must_use]
    pub fn granted_env(&self) -> &BTreeSet<String> {
        &self.granted_env
    }

    /// Granted read-accessible host filesystem roots beyond `container_dirs`.
    #[must_use]
    pub fn granted_paths(&self) -> &BTreeSet<PathBuf> {
        &self.granted_paths
    }

    /// Granted write-accessible host filesystem roots beyond `container_dirs`.
    #[must_use]
    pub fn granted_write_paths(&self) -> &BTreeSet<PathBuf> {
        &self.granted_write_paths
    }

    /// Whether private/loopback/link-local IPs are allowed for outbound `net:connect`.
    #[must_use]
    pub fn allow_private_net(&self) -> bool {
        self.allow_private_net
    }

    /// Whether private/loopback/link-local IPs are allowed for inbound `net:listen`.
    #[must_use]
    pub fn allow_private_listen(&self) -> bool {
        self.allow_private_listen
    }

    /// Returns the `O(1)` compiled outbound allow host/IP rule set.
    #[must_use]
    pub fn compiled_granted_hosts(&self) -> &CompiledHostRuleSet {
        &self.compiled.granted_hosts
    }

    /// Returns the `O(1)` compiled outbound deny host/IP rule set.
    #[must_use]
    pub fn compiled_denied_hosts(&self) -> &CompiledHostRuleSet {
        &self.compiled.denied_hosts
    }
}

#[cfg(not(verus))]
fn hash_permission_rules(rules: &SharedPermissionRules) -> u64 {
    let mut hasher = DefaultHasher::new();
    rules.hash(&mut hasher);
    hasher.finish()
}

// ------------------------------------------------------------------------
// `parking_lot::Mutex` Host Policy Interner (ADR-0010)
// ------------------------------------------------------------------------

/// Ref-counted slot wrapping a [`SharedPermissionRules`] profile inside a
/// host-owned [`PermissionPolicyInterner`].
#[derive(Debug)]
#[cfg(not(verus))]
pub struct InternedRulesSlot {
    rules: SharedPermissionRules,
    hash: u64,
    owner: Weak<PermissionPolicyInterner>,
}

#[cfg(not(verus))]
impl InternedRulesSlot {
    fn standalone(rules: SharedPermissionRules) -> Self {
        let hash = hash_permission_rules(&rules);
        Self {
            rules,
            hash,
            owner: Weak::new(),
        }
    }

    /// Returns a reference to the immutable [`SharedPermissionRules`].
    #[must_use]
    pub fn rules(&self) -> &SharedPermissionRules {
        &self.rules
    }
}

#[cfg(not(verus))]
impl PartialEq for InternedRulesSlot {
    fn eq(&self, other: &Self) -> bool {
        self.rules == other.rules
    }
}

#[cfg(not(verus))]
impl Eq for InternedRulesSlot {}

#[cfg(not(verus))]
impl Drop for InternedRulesSlot {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.upgrade() {
            owner.remove_slot(self.hash, self as *const Self);
        }
    }
}

#[cfg(not(verus))]
static EMPTY_RESTRICTED_RULES_SLOT: OnceLock<Arc<InternedRulesSlot>> = OnceLock::new();

#[cfg(not(verus))]
fn empty_restricted_rules_slot() -> Arc<InternedRulesSlot> {
    Arc::clone(EMPTY_RESTRICTED_RULES_SLOT.get_or_init(|| {
        Arc::new(InternedRulesSlot::standalone(
            SharedPermissionRules::default(),
        ))
    }))
}

#[cfg(not(verus))]
const INITIAL_SWEEP_WATERMARK: usize = 64;

#[derive(Debug)]
#[cfg(not(verus))]
struct InternerState {
    buckets: HashMap<u64, Vec<Weak<InternedRulesSlot>>>,
    next_sweep_len: usize,
}

#[cfg(not(verus))]
impl Default for InternerState {
    fn default() -> Self {
        Self {
            buckets: HashMap::new(),
            next_sweep_len: INITIAL_SWEEP_WATERMARK,
        }
    }
}

/// Host-owned weak-interning table backed by `parking_lot::Mutex` (ADR-0010)
/// that deduplicates identical [`SharedPermissionRules`] profiles across
/// plugins and deterministically reclaims entries when the last strong
/// reference drops.
#[derive(Debug, Default)]
#[cfg(not(verus))]
pub struct PermissionPolicyInterner {
    state: Mutex<InternerState>,
}

#[cfg(not(verus))]
impl PermissionPolicyInterner {
    /// Creates a new host-owned `Arc<PermissionPolicyInterner>`.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Interns `rules`, returning an existing `Arc<InternedRulesSlot>` when an
    /// identical live profile is already present, or inserting a new weak
    /// reference otherwise.
    #[must_use]
    pub fn intern(self: &Arc<Self>, rules: SharedPermissionRules) -> Arc<InternedRulesSlot> {
        let hash = hash_permission_rules(&rules);
        // Declared BEFORE locking `self.state` so Rust's reverse-declaration
        // drop order guarantees the MutexGuard is always released before any
        // upgraded `Arc<InternedRulesSlot>` can drop and re-enter `remove_slot`.
        let mut drop_after_unlock: Vec<Arc<InternedRulesSlot>> = Vec::new();

        let mut state = self.state.lock();

        if let Some(bucket) = state.buckets.get_mut(&hash) {
            let mut found: Option<Arc<InternedRulesSlot>> = None;
            bucket.retain(|weak| {
                let Some(strong) = weak.upgrade() else {
                    return false;
                };
                if found.is_none() && strong.rules == rules {
                    found = Some(strong);
                } else {
                    drop_after_unlock.push(strong);
                }
                true
            });
            if let Some(existing) = found {
                return existing;
            }
            if bucket.is_empty() {
                state.buckets.remove(&hash);
            }
        }

        if state.buckets.len() >= state.next_sweep_len {
            state.buckets.retain(|_, bucket| {
                bucket.retain(|weak| weak.strong_count() > 0);
                !bucket.is_empty()
            });
            state.next_sweep_len = state
                .buckets
                .len()
                .saturating_mul(2)
                .max(INITIAL_SWEEP_WATERMARK);
        }

        let slot = Arc::new(InternedRulesSlot {
            rules,
            hash,
            owner: Arc::downgrade(self),
        });
        state
            .buckets
            .entry(hash)
            .or_default()
            .push(Arc::downgrade(&slot));
        slot
    }

    fn remove_slot(&self, hash: u64, slot_ptr: *const InternedRulesSlot) {
        let mut state = self.state.lock();
        let remove_bucket = if let Some(bucket) = state.buckets.get_mut(&hash) {
            bucket.retain(|w| !std::ptr::eq(Weak::as_ptr(w), slot_ptr));
            bucket.is_empty()
        } else {
            false
        };
        if remove_bucket {
            state.buckets.remove(&hash);
        }
    }

    /// Compiles and interns a [`PermissionGrant`] inside this host interner.
    pub fn compile_grant(
        self: &Arc<Self>,
        plugin_id: impl Into<String>,
        entitlements: &PermissionEntitlements,
        lock_entry: Option<&PermissionLockEntry>,
        policy: &PermissionPolicyConfig,
        container_dirs: Option<ContainerDirs>,
    ) -> Result<PermissionGrant, PermissionError> {
        let plugin_id = plugin_id.into();
        validate_optional_container_dirs(&plugin_id, container_dirs.as_ref())?;
        let (plugin_id, rules) = compile_rules(plugin_id, entitlements, lock_entry, policy)?;
        let slot = self.intern(rules);
        Ok(PermissionGrant {
            plugin_id,
            container_dirs,
            slot,
        })
    }

    /// Compiles and interns a [`PermissionChecker`] inside this host interner.
    pub fn compile_checker(
        self: &Arc<Self>,
        plugin_id: impl Into<String>,
        entitlements: &PermissionEntitlements,
        lock_entry: Option<&PermissionLockEntry>,
        policy: &PermissionPolicyConfig,
        container_dirs: Option<ContainerDirs>,
    ) -> Result<PermissionChecker, PermissionError> {
        let grant =
            self.compile_grant(plugin_id, entitlements, lock_entry, policy, container_dirs)?;
        Ok(PermissionChecker::new(grant))
    }

    /// Compiles and interns a [`PluginAuthority`] inside this host interner.
    pub fn compile_authority(
        self: &Arc<Self>,
        plugin_id: impl Into<String>,
        entitlements: &PermissionEntitlements,
        lock_entry: Option<&PermissionLockEntry>,
        policy: &PermissionPolicyConfig,
        container_dirs: Option<ContainerDirs>,
    ) -> Result<PluginAuthority, PermissionError> {
        let checker =
            self.compile_checker(plugin_id, entitlements, lock_entry, policy, container_dirs)?;
        Ok(PluginAuthority::new(Arc::new(checker)))
    }

    /// Returns the number of live deduplicated rule profiles currently tracked.
    #[must_use]
    pub fn live_entry_count(&self) -> usize {
        let state = self.state.lock();
        state
            .buckets
            .values()
            .flat_map(|bucket| bucket.iter())
            .filter(|weak| weak.strong_count() > 0)
            .count()
    }

    /// Returns the total number of weak slots currently stored.
    #[must_use]
    pub fn total_slot_count(&self) -> usize {
        let state = self.state.lock();
        state.buckets.values().map(Vec::len).sum()
    }

    /// Returns the number of hash buckets currently allocated in the table.
    #[must_use]
    pub fn bucket_count(&self) -> usize {
        let state = self.state.lock();
        state.buckets.len()
    }
}

#[cfg(not(verus))]
fn validate_optional_container_dirs(
    plugin_id: &str,
    container_dirs: Option<&ContainerDirs>,
) -> Result<(), PermissionError> {
    if let Some(dirs) = container_dirs {
        dirs.validate()
            .map_err(|reason| PermissionError::InvalidManifest {
                plugin_id: plugin_id.to_owned(),
                reason: reason.to_owned(),
            })?;
    }
    Ok(())
}

// ------------------------------------------------------------------------
// `PermissionGrant` & `compile_rules`
// ------------------------------------------------------------------------

/// Immutable compiled grant set for a single plugin generation.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg(not(verus))]
pub struct PermissionGrant {
    plugin_id: String,
    container_dirs: Option<ContainerDirs>,
    slot: Arc<InternedRulesSlot>,
}

#[cfg(not(verus))]
impl PermissionGrant {
    /// Compiles a fail-closed [`PermissionGrant`] from validated manifest
    /// `entitlements`, optional `lock_entry`, operator `policy`, and
    /// `container_dirs` using strict `deny > allow > lock > preset` precedence.
    pub fn compile(
        plugin_id: impl Into<String>,
        entitlements: &PermissionEntitlements,
        lock_entry: Option<&PermissionLockEntry>,
        policy: &PermissionPolicyConfig,
        container_dirs: Option<ContainerDirs>,
    ) -> Result<Self, PermissionError> {
        let plugin_id = plugin_id.into();
        validate_optional_container_dirs(&plugin_id, container_dirs.as_ref())?;
        let (plugin_id, rules) = compile_rules(plugin_id, entitlements, lock_entry, policy)?;
        Ok(Self {
            plugin_id,
            container_dirs,
            slot: Arc::new(InternedRulesSlot::standalone(rules)),
        })
    }

    /// Constructs a maximally restrictive, deny-all [`PermissionGrant`] reusing
    /// the process-wide empty restricted rules slot.
    pub fn restricted_deny_all(
        plugin_id: impl Into<String>,
        container_dirs: Option<ContainerDirs>,
    ) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            container_dirs,
            slot: empty_restricted_rules_slot(),
        }
    }

    /// Constructs a [`PermissionGrant`] from pre-interned parts.
    pub fn from_slot(
        plugin_id: impl Into<String>,
        container_dirs: Option<ContainerDirs>,
        slot: Arc<InternedRulesSlot>,
    ) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            container_dirs,
            slot,
        }
    }

    /// Computes the privilege-escalation diff from `self` (active generation)
    /// to `candidate` (hot-reload or upgrade generation) using shared port-scoped
    /// host subsumption (`host_port_subsumes_bytes`).
    #[must_use]
    pub fn diff_upgrade(&self, candidate: &PermissionGrant) -> PermissionUpgradeDiff {
        let prev = self.rules();
        let next = candidate.rules();

        let mut prev_fs_rules = BTreeSet::new();
        for p in &prev.granted_paths {
            prev_fs_rules.insert(FsScopeRule::read(p.clone()));
        }
        for p in &prev.granted_write_paths {
            prev_fs_rules.insert(FsScopeRule::write(p.clone()));
        }

        let mut added_paths = BTreeSet::new();
        for p in &next.granted_paths {
            let rule = FsScopeRule::read(p.clone());
            if !approved_paths_subsume(&prev_fs_rules, &rule) {
                added_paths.insert(rule);
            }
        }
        for p in &next.granted_write_paths {
            let rule = FsScopeRule::write(p.clone());
            if !approved_paths_subsume(&prev_fs_rules, &rule) {
                added_paths.insert(rule);
            }
        }

        let added_permissions = next
            .granted_permissions
            .iter()
            .filter(|p| {
                !approved_permissions_subsume(
                    &prev.granted_permissions,
                    p,
                    &prev_fs_rules,
                    &prev.granted_hosts,
                )
            })
            .cloned()
            .collect();

        let added_hosts = next
            .granted_hosts
            .iter()
            .filter(|h| !approved_hosts_subsume(&prev.granted_hosts, h))
            .cloned()
            .collect();

        PermissionUpgradeDiff {
            added_permissions,
            added_hosts,
            added_env: next
                .granted_env
                .difference(&prev.granted_env)
                .cloned()
                .collect(),
            added_paths,
            escalated_private_ips: !prev.allow_private_net && next.allow_private_net,
            escalated_private_listen: !prev.allow_private_listen && next.allow_private_listen,
            downgraded_to_unsealed: false,
        }
    }

    /// Returns the canonical plugin ID.
    #[must_use]
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    /// Returns the optional scoped container directories owned by this plugin.
    #[must_use]
    pub fn container_dirs(&self) -> Option<&ContainerDirs> {
        self.container_dirs.as_ref()
    }

    /// Returns the immutable [`SharedPermissionRules`] profile.
    #[must_use]
    pub fn rules(&self) -> &SharedPermissionRules {
        &self.slot.rules
    }

    /// Returns `true` if `self` and `other` share the exact same deduplicated
    /// [`InternedRulesSlot`] allocation.
    #[must_use]
    pub fn shares_rules_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.slot, &other.slot)
    }

    /// Active preset used during compilation.
    #[must_use]
    pub fn preset(&self) -> PermissionPreset {
        self.rules().preset()
    }

    /// Granted permission IDs (built-in and custom).
    #[must_use]
    pub fn granted_permissions(&self) -> &BTreeSet<String> {
        self.rules().granted_permissions()
    }

    /// Explicitly denied permission IDs.
    #[must_use]
    pub fn denied_permissions(&self) -> &BTreeSet<String> {
        self.rules().denied_permissions()
    }

    /// Granted exact outbound network hosts.
    #[must_use]
    pub fn granted_hosts(&self) -> &BTreeSet<String> {
        self.rules().granted_hosts()
    }

    /// Explicitly denied outbound network hosts.
    #[must_use]
    pub fn denied_hosts(&self) -> &BTreeSet<String> {
        self.rules().denied_hosts()
    }

    /// Granted environment variable names.
    #[must_use]
    pub fn granted_env(&self) -> &BTreeSet<String> {
        self.rules().granted_env()
    }

    /// Granted read-accessible host filesystem roots beyond `container_dirs`.
    #[must_use]
    pub fn granted_paths(&self) -> &BTreeSet<PathBuf> {
        self.rules().granted_paths()
    }

    /// Granted write-accessible host filesystem roots beyond `container_dirs`.
    #[must_use]
    pub fn granted_write_paths(&self) -> &BTreeSet<PathBuf> {
        self.rules().granted_write_paths()
    }

    /// Whether private/loopback/link-local IPs are allowed for outbound `net:connect`.
    #[must_use]
    pub fn allow_private_net(&self) -> bool {
        self.rules().allow_private_net()
    }

    /// Whether private/loopback/link-local IPs are allowed for inbound `net:listen`.
    #[must_use]
    pub fn allow_private_listen(&self) -> bool {
        self.rules().allow_private_listen()
    }
}

#[cfg(not(verus))]
fn insert_validated_fs_rule(
    plugin_id: &str,
    rule: &FsScopeRule,
    granted_permissions: &mut BTreeSet<String>,
    granted_paths: &mut BTreeSet<PathBuf>,
    granted_write_paths: &mut BTreeSet<PathBuf>,
) -> Result<(), PermissionError> {
    let normalized = parse_fs_rule_normalized(rule, plugin_id)?;
    match normalized.mode {
        FsAccessMode::Read => {
            granted_permissions.insert("fs:read".to_owned());
            if normalized.path.is_absolute() {
                granted_paths.insert(normalized.path);
            }
        }
        FsAccessMode::Write => {
            granted_permissions.insert("fs:read".to_owned());
            granted_permissions.insert("fs:write".to_owned());
            if normalized.path.is_absolute() {
                granted_paths.insert(normalized.path.clone());
                granted_write_paths.insert(normalized.path);
            }
        }
    }
    Ok(())
}

#[cfg(not(verus))]
fn compile_rules(
    plugin_id: String,
    entitlements: &PermissionEntitlements,
    lock_entry: Option<&PermissionLockEntry>,
    policy: &PermissionPolicyConfig,
) -> Result<(String, SharedPermissionRules), PermissionError> {
    validate_plugin_id(&plugin_id).map_err(|reason| PermissionError::InvalidManifest {
        plugin_id: plugin_id.clone(),
        reason: reason.to_owned(),
    })?;
    entitlements
        .validate(&plugin_id)
        .map_err(|reason| PermissionError::InvalidManifest {
            plugin_id: plugin_id.clone(),
            reason,
        })?;

    let mut granted_permissions = BTreeSet::new();
    let mut granted_hosts = BTreeSet::new();
    let mut granted_env = BTreeSet::new();
    let mut granted_paths = BTreeSet::new();
    let mut granted_write_paths = BTreeSet::new();
    let mut allow_private_net = policy.allow_private_net;
    let mut allow_private_listen = policy.allow_private_listen;

    // 1. Preset baseline (lowest precedence).
    match policy.preset {
        PermissionPreset::Restricted => {}
        PermissionPreset::Standard => {
            granted_permissions.insert("service:call".to_owned());
            granted_permissions.insert("service:provide".to_owned());
            granted_permissions.insert("event:emit".to_owned());
            granted_permissions.insert("event:subscribe".to_owned());
            granted_permissions.insert("event:query".to_owned());
            granted_permissions.insert("event:waterfall".to_owned());
        }
        PermissionPreset::Trusted => {
            granted_permissions.insert("service:call".to_owned());
            granted_permissions.insert("service:provide".to_owned());
            granted_permissions.insert("event:emit".to_owned());
            granted_permissions.insert("event:subscribe".to_owned());
            granted_permissions.insert("event:query".to_owned());
            granted_permissions.insert("event:waterfall".to_owned());
            granted_permissions.insert("net:https".to_owned());
            granted_permissions.insert("net:connect".to_owned());
            for req in &entitlements.required {
                match req {
                    PermissionRequirement::FsRead { targets, .. } => {
                        granted_permissions.insert("fs:read".to_owned());
                        for target in targets {
                            let parsed = FsPathTarget::parse(target)
                                .expect("validated by PermissionEntitlements::validate");
                            if parsed.as_path().is_absolute() {
                                granted_paths.insert(parsed.into_path_buf());
                            }
                        }
                    }
                    PermissionRequirement::FsWrite { targets, .. } => {
                        granted_permissions.insert("fs:read".to_owned());
                        granted_permissions.insert("fs:write".to_owned());
                        for target in targets {
                            let parsed = FsPathTarget::parse(target)
                                .expect("validated by PermissionEntitlements::validate");
                            if parsed.as_path().is_absolute() {
                                let p = parsed.into_path_buf();
                                granted_paths.insert(p.clone());
                                granted_write_paths.insert(p);
                            }
                        }
                    }
                    PermissionRequirement::NetConnect { targets, .. } => {
                        granted_permissions.insert("net:connect".to_owned());
                        for target in targets {
                            granted_hosts.insert(normalize_host(target));
                        }
                    }
                    PermissionRequirement::NetListen { .. } => {
                        granted_permissions.insert("net:listen".to_owned());
                    }
                    PermissionRequirement::EnvRead { targets, .. } => {
                        granted_permissions.insert("env:read".to_owned());
                        for target in targets {
                            granted_env.insert(target.trim().to_owned());
                        }
                    }
                    PermissionRequirement::SysExec { .. } => {}
                    PermissionRequirement::Custom { targets, .. } => {
                        for target in targets {
                            granted_permissions.insert(normalize_permission_id(target));
                        }
                    }
                }
            }
        }
    }

    // 2. Lockfile approved entitlements (overrides preset; validated fail-closed).
    if let Some(lock) = lock_entry {
        if lock.plugin_id != plugin_id {
            return Err(PermissionError::InvalidManifest {
                plugin_id: plugin_id.clone(),
                reason: format!(
                    "lockfile entry plugin_id '{}' does not match target plugin '{}'",
                    lock.plugin_id, plugin_id
                ),
            });
        }
        lock.validate()?;
        granted_permissions.extend(
            lock.approved_permissions
                .iter()
                .map(|p| normalize_permission_id(p)),
        );
        if !lock.approved_hosts.is_empty() {
            granted_permissions.insert("net:connect".to_owned());
        }
        granted_hosts.extend(lock.approved_hosts.iter().map(|h| normalize_host(h)));
        granted_env.extend(lock.approved_env.iter().cloned());
        for rule in &lock.approved_paths {
            insert_validated_fs_rule(
                &plugin_id,
                rule,
                &mut granted_permissions,
                &mut granted_paths,
                &mut granted_write_paths,
            )?;
        }
        if lock.allow_private_ips {
            allow_private_net = true;
        }
        if lock.allow_private_listen {
            allow_private_listen = true;
        }
    }

    // 3. Explicit operator `allow` overrides (overrides lock & preset).
    for raw_allow in &policy.allow {
        if raw_allow.trim().is_empty() || raw_allow.contains('*') {
            return Err(PermissionError::InvalidManifest {
                plugin_id: plugin_id.clone(),
                reason: format!("invalid policy.allow entry '{raw_allow}'"),
            });
        }
        granted_permissions.insert(normalize_permission_id(raw_allow));
    }
    if !policy.allow_hosts.is_empty() {
        granted_permissions.insert("net:connect".to_owned());
    }
    for raw_host in &policy.allow_hosts {
        if parse_host_rule(raw_host).is_none() {
            return Err(PermissionError::InvalidManifest {
                plugin_id: plugin_id.clone(),
                reason: format!("invalid policy.allow_hosts entry '{raw_host}'"),
            });
        }
        granted_hosts.insert(normalize_host(raw_host));
    }
    for env_key in &policy.allow_env {
        validate_env_key_syntax(env_key).map_err(|reason| PermissionError::InvalidManifest {
            plugin_id: plugin_id.clone(),
            reason: format!("invalid policy.allow_env entry '{env_key}': {reason}"),
        })?;
        granted_env.insert(env_key.clone());
    }
    for rule in &policy.allow_paths {
        insert_validated_fs_rule(
            &plugin_id,
            rule,
            &mut granted_permissions,
            &mut granted_paths,
            &mut granted_write_paths,
        )?;
    }

    // 4. Explicit operator `deny` (HIGHEST precedence — strips any dominated grant).
    let mut denied_permissions = BTreeSet::new();
    for raw_deny in &policy.deny {
        if raw_deny.trim().is_empty() || raw_deny.contains('*') {
            return Err(PermissionError::InvalidManifest {
                plugin_id: plugin_id.clone(),
                reason: format!("invalid policy.deny entry '{raw_deny}'"),
            });
        }
        denied_permissions.insert(normalize_permission_id(raw_deny));
    }
    let mut denied_hosts = BTreeSet::new();
    for raw_dhost in &policy.deny_hosts {
        if parse_host_rule(raw_dhost).is_none() {
            return Err(PermissionError::InvalidManifest {
                plugin_id: plugin_id.clone(),
                reason: format!("invalid policy.deny_hosts entry '{raw_dhost}'"),
            });
        }
        denied_hosts.insert(normalize_host(raw_dhost));
    }

    granted_permissions.retain(|granted| {
        if is_permission_denied_in_set(&denied_permissions, granted) {
            return false;
        }
        if let Some(granted_listen) = granted.strip_prefix("net:listen:") {
            return !denied_permissions.iter().any(|d| {
                d.strip_prefix("net:listen:")
                    .is_some_and(|denied_listen| host_rule_matches(denied_listen, granted_listen))
            });
        }
        true
    });

    if is_permission_denied_in_set(&denied_permissions, "env:read") {
        granted_env.clear();
    }
    if is_permission_denied_in_set(&denied_permissions, "fs:read") {
        granted_paths.clear();
        granted_write_paths.clear();
    } else if is_permission_denied_in_set(&denied_permissions, "fs:write") {
        granted_write_paths.clear();
    }

    let all_outbound_denied = is_permission_denied_in_set(&denied_permissions, "net:connect")
        || (is_permission_denied_in_set(&denied_permissions, "net:http")
            && is_permission_denied_in_set(&denied_permissions, "net:https"));
    if all_outbound_denied {
        granted_hosts.clear();
    } else {
        granted_hosts.retain(|h| !denied_hosts.iter().any(|d| host_rule_matches(d, h)));
    }

    if is_permission_denied_in_set(&denied_permissions, "net:private") {
        allow_private_net = false;
        allow_private_listen = false;
    }
    if is_permission_denied_in_set(&denied_permissions, "net:listen") {
        allow_private_listen = false;
    }

    let rules = SharedPermissionRules::compile_for_plugin(
        &plugin_id,
        UncompiledPermissionRules {
            preset: policy.preset,
            granted_permissions,
            denied_permissions,
            granted_hosts,
            denied_hosts,
            granted_env,
            granted_paths,
            granted_write_paths,
            allow_private_net,
            allow_private_listen,
        },
    )?;

    Ok((plugin_id, rules))
}

// ------------------------------------------------------------------------
// Permission & Host Normalization + Zero-Alloc Fast Host/IP Parser
// ------------------------------------------------------------------------

/// Zero-allocation fast-path canonicalizer for built-in and custom permission IDs.
#[must_use]
#[cfg(not(verus))]
pub fn normalize_permission_id_cow(perm_id: &str) -> Cow<'_, str> {
    let trimmed = perm_id.trim();
    if let Some(rest) = trimmed.strip_prefix("sys:exec:") {
        let rest_trimmed = rest.trim();
        if rest_trimmed.len() == rest.len() {
            return Cow::Borrowed(trimmed);
        }
        return Cow::Owned(format!("sys:exec:{rest_trimmed}"));
    }
    if let Some(rest) = trimmed.strip_prefix("sys.exec:") {
        return Cow::Owned(format!("sys:exec:{}", rest.trim()));
    }
    if let Some(rest) = trimmed
        .strip_prefix("net.listen:")
        .or_else(|| trimmed.strip_prefix("net:listen:"))
    {
        let norm = normalize_host(rest);
        if trimmed.starts_with("net:listen:") && norm == rest {
            return Cow::Borrowed(trimmed);
        }
        return Cow::Owned(format!("net:listen:{norm}"));
    }
    match trimmed {
        "fs.read" => Cow::Borrowed("fs:read"),
        "fs.write" => Cow::Borrowed("fs:write"),
        "env.read" => Cow::Borrowed("env:read"),
        "net.connect" => Cow::Borrowed("net:connect"),
        "net.listen" => Cow::Borrowed("net:listen"),
        "net.http" => Cow::Borrowed("net:http"),
        "net.https" => Cow::Borrowed("net:https"),
        "net.private" => Cow::Borrowed("net:private"),
        "sys.exec" => Cow::Borrowed("sys:exec"),
        "sys.native-load" => Cow::Borrowed("sys:native-load"),
        other => {
            if let Some(action) = other.strip_prefix("service.")
                && !action.is_empty()
                && !action.contains('.')
                && !action.contains(':')
            {
                return Cow::Owned(format!("service:{action}"));
            }
            if let Some(action) = other.strip_prefix("event.")
                && !action.is_empty()
                && !action.contains('.')
                && !action.contains(':')
            {
                return Cow::Owned(format!("event:{action}"));
            }
            Cow::Borrowed(other)
        }
    }
}

/// Canonicalizes built-in permission IDs so dot-separated manifest domains
/// and colon-separated policy IDs match identically.
#[must_use]
#[cfg(not(verus))]
pub fn normalize_permission_id(perm_id: &str) -> String {
    normalize_permission_id_cow(perm_id).into_owned()
}

#[cfg(not(verus))]
fn parse_ipv6_with_optional_zone(raw: &str) -> Option<Ipv6Addr> {
    if let Some((addr_part, zone)) = raw.split_once('%') {
        if zone.is_empty()
            || !zone
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return None;
        }
        addr_part.parse::<Ipv6Addr>().ok()
    } else {
        raw.parse::<Ipv6Addr>().ok()
    }
}

#[cfg(not(verus))]
struct StackIpBuf {
    bytes: [u8; 46],
    len: u8,
}

#[cfg(not(verus))]
impl StackIpBuf {
    fn format(ip: IpAddr) -> Self {
        let mut bytes = [0u8; 46];
        let mut cursor = &mut bytes[..];
        let _ = write!(cursor, "{ip}");
        let remaining = cursor.len();
        Self {
            bytes,
            len: (46 - remaining) as u8,
        }
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap_or("")
    }
}

#[cfg(not(verus))]
enum FastHost<'a> {
    Borrowed(&'a str),
    StackIp(StackIpBuf),
    Owned(String),
}

#[cfg(not(verus))]
impl FastHost<'_> {
    #[inline]
    fn as_str(&self) -> &str {
        match self {
            Self::Borrowed(s) => s,
            Self::StackIp(buf) => buf.as_str(),
            Self::Owned(s) => s.as_str(),
        }
    }
}

#[cfg(not(verus))]
fn is_simple_lowercase_ascii_domain(raw: &str) -> bool {
    if raw.is_empty() || raw.contains("xn--") {
        return false;
    }
    let mut last_label = "";
    for label in raw.split('.') {
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        let bytes = label.as_bytes();
        if matches!(bytes.first(), Some(b'-' | b'_')) || matches!(bytes.last(), Some(b'-' | b'_')) {
            return false;
        }
        if !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(*b, b'-' | b'_'))
        {
            return false;
        }
        last_label = label;
    }
    last_label
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_lowercase)
}

/// Zero-allocation fast host/IP parser for hot `check_net_connect` / `check_net_listen`
/// paths when inputs are already lowercase ASCII domains or IPv4/IPv6 literals.
#[cfg(not(verus))]
fn parse_host_rule_fast(raw: &str) -> Option<(FastHost<'_>, Option<u16>, Option<IpAddr>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        let v6 = parse_ipv6_with_optional_zone(host)?;
        let canon_ip = canonicalize_ip_addr(IpAddr::V6(v6));
        let after = &rest[end + 1..];
        let port = if after.is_empty() {
            None
        } else {
            let port_str = after.strip_prefix(':')?;
            if !port_str.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some(port_str.parse::<u16>().ok().filter(|&p| p > 0)?)
        };
        return Some((
            FastHost::StackIp(StackIpBuf::format(canon_ip)),
            port,
            Some(canon_ip),
        ));
    }
    if let Some(v6) = parse_ipv6_with_optional_zone(trimmed) {
        let canon_ip = canonicalize_ip_addr(IpAddr::V6(v6));
        return Some((
            FastHost::StackIp(StackIpBuf::format(canon_ip)),
            None,
            Some(canon_ip),
        ));
    }
    let (host_part, port) = if let Some((h, port_str)) = trimmed.rsplit_once(':')
        && !h.contains(':')
        && !port_str.is_empty()
        && port_str.bytes().all(|b| b.is_ascii_digit())
    {
        let p = port_str.parse::<u16>().ok().filter(|&p| p > 0)?;
        (h, Some(p))
    } else {
        if trimmed.contains(':') {
            return None;
        }
        (trimmed, None)
    };

    if host_part.is_empty() {
        return None;
    }
    if host_part.contains('%') {
        let v6 = parse_ipv6_with_optional_zone(host_part)?;
        let canon_ip = canonicalize_ip_addr(IpAddr::V6(v6));
        return Some((
            FastHost::StackIp(StackIpBuf::format(canon_ip)),
            port,
            Some(canon_ip),
        ));
    }
    if let Ok(ip) = host_part.parse::<IpAddr>() {
        let canon_ip = canonicalize_ip_addr(ip);
        return Some((
            FastHost::StackIp(StackIpBuf::format(canon_ip)),
            port,
            Some(canon_ip),
        ));
    }
    let stripped = host_part.strip_suffix('.').unwrap_or(host_part);
    if is_simple_lowercase_ascii_domain(stripped) {
        return Some((FastHost::Borrowed(stripped), port, None));
    }
    // Cold fallback for mixed-case, IDNA/punycode, or hex/octal IPv4 forms via `url::Host`.
    let lower = host_part.to_ascii_lowercase();
    match url::Host::parse(&lower).ok()? {
        url::Host::Ipv4(v4) => {
            let canon_ip = IpAddr::V4(v4);
            Some((
                FastHost::StackIp(StackIpBuf::format(canon_ip)),
                port,
                Some(canon_ip),
            ))
        }
        url::Host::Ipv6(v6) => {
            let canon_ip = canonicalize_ip_addr(IpAddr::V6(v6));
            Some((
                FastHost::StackIp(StackIpBuf::format(canon_ip)),
                port,
                Some(canon_ip),
            ))
        }
        url::Host::Domain(domain) => {
            let dom_trimmed = domain.trim_end_matches('.');
            if dom_trimmed.is_empty() {
                None
            } else {
                Some((FastHost::Owned(dom_trimmed.to_owned()), port, None))
            }
        }
    }
}

/// Parses a host or `host:port` / `[ipv6]:port` / bare IPv6 rule into
/// `(normalized_host_without_brackets, Option<port>)`.
#[must_use]
#[cfg(not(verus))]
pub fn parse_host_rule(raw: &str) -> Option<(String, Option<u16>)> {
    let (host, port, _) = parse_host_rule_fast(raw)?;
    Some((host.as_str().to_owned(), port))
}

/// Returns `true` if `rule` matches `candidate`. A portless rule matches all ports.
#[must_use]
#[cfg(not(verus))]
pub fn host_rule_matches(rule: &str, candidate: &str) -> bool {
    let (Some((rule_host, rule_port, _)), Some((cand_host, cand_port, _))) =
        (parse_host_rule_fast(rule), parse_host_rule_fast(candidate))
    else {
        return false;
    };
    host_port_subsumes_bytes(
        rule_host.as_str().as_bytes(),
        rule_port,
        cand_host.as_str().as_bytes(),
        cand_port,
    )
}

#[inline]
#[cfg(not(verus))]
fn is_private_hostname(bare_host: &str) -> bool {
    bare_host == "localhost"
        || bare_host.ends_with(".localhost")
        || bare_host.ends_with(".local")
        || bare_host.ends_with(".internal")
}

#[cfg(not(verus))]
fn format_host_port(bare_host: &str, port: Option<u16>) -> String {
    match port {
        Some(p) if bare_host.contains(':') => format!("[{bare_host}]:{p}"),
        Some(p) => format!("{bare_host}:{p}"),
        None => bare_host.to_owned(),
    }
}

#[cfg(not(verus))]
fn normalize_host_fallback(host: &str) -> String {
    host.trim()
        .to_ascii_lowercase()
        .trim_end_matches('.')
        .to_owned()
}

/// Normalizes a hostname or `host:port` specifier for case-insensitive matching.
#[must_use]
#[cfg(not(verus))]
pub fn normalize_host(host: &str) -> String {
    if let Some((h, port, _)) = parse_host_rule_fast(host) {
        return format_host_port(h.as_str(), port);
    }
    normalize_host_fallback(host)
}

/// Human-readable localized audit line for CLI/UI permission prompts.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg(not(verus))]
pub struct PermissionAuditItem {
    /// Permission identifier.
    pub id: String,
    /// Protection level (`Normal` vs `Dangerous`).
    pub level: PermissionLevel,
    /// Sanitized localized description for the requested BCP 47 locale.
    pub description: String,
    /// Whether this permission is currently granted.
    pub granted: bool,
}

/// Target descriptor for a single-entry outbound [`PermissionChecker::check_net_connect`] check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(not(verus))]
pub struct NetConnectTarget<'a> {
    /// Hostname, IP literal, or `host:port` / `[ipv6]:port` specifier.
    pub host: &'a str,
    /// Optional explicit port (must not be `0` or conflict with a port in `host`).
    pub port: Option<u16>,
    /// Optional resolved IP address for DNS-rebinding / SSRF enforcement.
    pub resolved_ip: Option<IpAddr>,
    /// Optional scheme indicator:
    /// - `Some(true)`: HTTPS (`net:https`, default port 443 when portless).
    /// - `Some(false)`: plaintext HTTP (`net:http`, default port 80 when portless).
    /// - `None`: scheme-agnostic TCP connect (`net:connect`).
    pub is_https: Option<bool>,
}

#[cfg(not(verus))]
impl<'a> NetConnectTarget<'a> {
    /// Creates a scheme-agnostic outbound target for `host`.
    #[must_use]
    pub const fn new(host: &'a str) -> Self {
        Self {
            host,
            port: None,
            resolved_ip: None,
            is_https: None,
        }
    }

    /// Sets an explicit target port.
    #[must_use]
    pub const fn with_port(mut self, port: u16) -> Self {
        self.port = Some(port);
        self
    }

    /// Attaches a resolved IP address for SSRF / IP-deny checking.
    #[must_use]
    pub const fn with_resolved_ip(mut self, ip: IpAddr) -> Self {
        self.resolved_ip = Some(ip);
        self
    }

    /// Attaches an explicit HTTP (`false`) vs HTTPS (`true`) scheme flag.
    #[must_use]
    pub const fn with_https(mut self, is_https: bool) -> Self {
        self.is_https = Some(is_https);
        self
    }
}

/// Target descriptor for a single-entry inbound [`PermissionChecker::check_net_listen`] check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(not(verus))]
pub struct NetListenTarget<'a> {
    /// Bind hostname, IP literal, or `host:port` / `[ipv6]:port` specifier.
    pub host: &'a str,
    /// Optional explicit bind port (must not be `0` or conflict with a port in `host`).
    pub port: Option<u16>,
    /// Optional resolved IP address for hostname bind targets.
    pub resolved_ip: Option<IpAddr>,
}

#[cfg(not(verus))]
impl<'a> NetListenTarget<'a> {
    /// Creates a listen target for `host`.
    #[must_use]
    pub const fn new(host: &'a str) -> Self {
        Self {
            host,
            port: None,
            resolved_ip: None,
        }
    }

    /// Sets an explicit bind port.
    #[must_use]
    pub const fn with_port(mut self, port: u16) -> Self {
        self.port = Some(port);
        self
    }

    /// Attaches a resolved IP address for private-listen / IP-deny checking.
    #[must_use]
    pub const fn with_resolved_ip(mut self, ip: IpAddr) -> Self {
        self.resolved_ip = Some(ip);
        self
    }
}

// ------------------------------------------------------------------------
// `PluginAuthority` & `PermissionChecker`
// ------------------------------------------------------------------------

/// Non-optional, `O(1)`-clonable runtime authority token shared across Native,
/// Wasm, and JS executors.
#[derive(Clone, Debug)]
#[cfg(not(verus))]
pub struct PluginAuthority(Arc<PermissionChecker>);

#[cfg(not(verus))]
impl PluginAuthority {
    /// Wraps an existing `Arc<PermissionChecker>` as a [`PluginAuthority`].
    #[must_use]
    pub fn new(checker: Arc<PermissionChecker>) -> Self {
        Self(checker)
    }

    /// Constructs a [`PluginAuthority`] directly from a compiled [`PermissionGrant`].
    #[must_use]
    pub fn from_grant(grant: PermissionGrant) -> Self {
        Self(Arc::new(PermissionChecker::new(grant)))
    }

    /// Constructs a maximally restrictive, deny-all [`PluginAuthority`].
    #[must_use]
    pub fn restricted_deny_all(
        plugin_id: impl Into<String>,
        container_dirs: Option<ContainerDirs>,
    ) -> Self {
        Self::from_grant(PermissionGrant::restricted_deny_all(
            plugin_id,
            container_dirs,
        ))
    }

    /// Returns the canonical plugin ID governed by this authority.
    #[must_use]
    pub fn plugin_id(&self) -> &str {
        self.0.plugin_id()
    }

    /// Returns the optional scoped container directories owned by this plugin.
    #[must_use]
    pub fn container_dirs(&self) -> Option<&ContainerDirs> {
        self.0.container_dirs()
    }

    /// Returns a copy of this authority sharing the same interned permission rules
    /// but bound to `container_dirs`.
    #[must_use]
    pub fn with_container_dirs(&self, container_dirs: Option<ContainerDirs>) -> Self {
        let grant = PermissionGrant {
            plugin_id: self.0.grant.plugin_id.clone(),
            container_dirs,
            slot: Arc::clone(&self.0.grant.slot),
        };
        Self::from_grant(grant)
    }

    /// Returns a reference to the underlying [`PermissionChecker`].
    #[must_use]
    pub fn checker(&self) -> &PermissionChecker {
        &self.0
    }

    /// Returns a reference to the underlying `Arc<PermissionChecker>`.
    #[must_use]
    pub fn checker_arc(&self) -> &Arc<PermissionChecker> {
        &self.0
    }
}

#[cfg(not(verus))]
impl CallerPermissionCheck for PluginAuthority {
    fn has_permission(&self, caller_plugin_id: &str, permission_id: &str) -> bool {
        self.0.has_permission(caller_plugin_id, permission_id)
    }
}

#[inline]
#[cfg(not(verus))]
const fn outbound_protocol_permission(is_https: Option<bool>) -> &'static str {
    match is_https {
        Some(true) => "net:https",
        Some(false) => "net:http",
        None => "net:connect",
    }
}

#[cfg(not(verus))]
enum NetDenyResource<'a> {
    Raw(&'a str),
    Fallback(&'a str),
    ConflictingPort(&'a str, u16),
    HostPort(FastHost<'a>, Option<u16>),
    HostPortIp(FastHost<'a>, Option<u16>, IpAddr),
}

#[cfg(not(verus))]
struct NetDeny<'a> {
    permission: &'static str,
    resource: NetDenyResource<'a>,
    reason: &'static str,
}

#[cfg(not(verus))]
impl NetDeny<'_> {
    fn into_error(self, plugin_id: &str) -> PermissionError {
        let resource = match self.resource {
            NetDenyResource::Raw(raw) => raw.to_owned(),
            NetDenyResource::Fallback(raw) => normalize_host_fallback(raw),
            NetDenyResource::ConflictingPort(raw, port) => format!("{raw} (port {port})"),
            NetDenyResource::HostPort(host, port) => format_host_port(host.as_str(), port),
            NetDenyResource::HostPortIp(host, port, ip) => {
                format!("{} ({ip})", format_host_port(host.as_str(), port))
            }
        };
        PermissionError::Denied {
            plugin_id: plugin_id.to_owned(),
            permission: self.permission.to_owned(),
            resource,
            reason: self.reason.to_owned(),
        }
    }
}

/// Unified fail-closed runtime permission checker shared by Native, Wasmtime/WASI,
/// and JS executors.
#[derive(Clone, Debug)]
#[cfg(not(verus))]
pub struct PermissionChecker {
    grant: PermissionGrant,
    resolved_container_roots: Option<[PathBuf; 3]>,
}

#[cfg(not(verus))]
impl PermissionChecker {
    /// Constructs a checker backed by an immutable [`PermissionGrant`],
    /// pre-resolving `container_dirs` once so hot [`Self::check_fs_path`] calls
    /// perform zero per-call root canonicalization.
    #[must_use]
    pub fn new(grant: PermissionGrant) -> Self {
        let resolved_container_roots = grant.container_dirs.as_ref().and_then(|dirs| {
            if dirs.validate().is_err() {
                return None;
            }
            let data = resolve_with_symlink_check(&dirs.data_dir).ok()?;
            let cache = resolve_with_symlink_check(&dirs.cache_dir).ok()?;
            let tmp = resolve_with_symlink_check(&dirs.tmp_dir).ok()?;
            Some([data, cache, tmp])
        });
        Self {
            grant,
            resolved_container_roots,
        }
    }

    /// Constructs a checker directly from per-plugin identity and an interned
    /// [`InternedRulesSlot`].
    #[must_use]
    pub fn from_slot(
        plugin_id: impl Into<String>,
        container_dirs: Option<ContainerDirs>,
        slot: Arc<InternedRulesSlot>,
    ) -> Self {
        Self::new(PermissionGrant::from_slot(plugin_id, container_dirs, slot))
    }

    /// Returns the underlying immutable [`PermissionGrant`].
    #[must_use]
    pub fn grant(&self) -> &PermissionGrant {
        &self.grant
    }

    /// Returns the canonical plugin ID governed by this checker.
    #[must_use]
    pub fn plugin_id(&self) -> &str {
        self.grant.plugin_id()
    }

    /// Returns the optional scoped container directories owned by this plugin.
    #[must_use]
    pub fn container_dirs(&self) -> Option<&ContainerDirs> {
        self.grant.container_dirs()
    }

    /// Returns the immutable [`SharedPermissionRules`] profile.
    #[must_use]
    pub fn rules(&self) -> &SharedPermissionRules {
        self.grant.rules()
    }

    /// Sentinel-free domain-level probe returning `true` iff the unscoped
    /// capability `domain` is active and not denied. Rejects empty strings,
    /// wildcards (`"*"`), and target-bearing `<domain>:<scope>` strings.
    #[must_use]
    pub fn is_domain_active(&self, domain: &str) -> bool {
        let trimmed = domain.trim();
        if trimmed.contains('*') {
            return false;
        }
        let canonical = normalize_permission_id_cow(trimmed);
        let canon = canonical.as_ref();
        if canon.matches(':').count() != 1 {
            return false;
        }
        let rules = self.rules();
        if is_permission_denied_in_set(&rules.denied_permissions, canon) {
            return false;
        }
        match canon {
            "net:http" | "net:https" => {
                rules.granted_permissions.contains(canon)
                    || rules.granted_permissions.contains("net:connect")
            }
            _ => rules.granted_permissions.contains(canon),
        }
    }

    /// Sentinel-free target-scoped capability check for `(domain, scope)`.
    ///
    /// Rejects empty `domain`, empty `scope`, and any `'*'` wildcard character
    /// (`"*"` is never treated as a wildcard or unscoped fallback).
    #[must_use]
    pub fn check_domain_scope(&self, domain: &str, scope: &str) -> bool {
        let domain_trimmed = domain.trim();
        let scope_trimmed = scope.trim();
        if domain_trimmed.is_empty()
            || scope_trimmed.is_empty()
            || domain_trimmed.contains('*')
            || scope_trimmed.contains('*')
        {
            return false;
        }
        let canonical = normalize_permission_id_cow(domain_trimmed);
        let canon = canonical.as_ref();
        let rules = self.rules();
        if is_permission_denied_in_set(&rules.denied_permissions, canon) {
            return false;
        }
        if canon == "net:listen" {
            return self.allows_net_listen(NetListenTarget::new(scope_trimmed));
        }
        // Fast zero-allocation stack check for `<canon>:<scope_trimmed>` in BTreeSet.
        if let Some(scoped_hit) = self.check_explicit_scoped_grant_or_deny(canon, scope_trimmed) {
            return scoped_hit;
        }
        match canon {
            "net:connect" => self.allows_net_connect(NetConnectTarget::new(scope_trimmed)),
            "net:https" => {
                self.allows_net_connect(NetConnectTarget::new(scope_trimmed).with_https(true))
            }
            "net:http" => {
                self.allows_net_connect(NetConnectTarget::new(scope_trimmed).with_https(false))
            }
            "fs:read" => self
                .check_fs_path(Path::new(scope_trimmed), FsAccessMode::Read)
                .is_ok(),
            "fs:write" => self
                .check_fs_path(Path::new(scope_trimmed), FsAccessMode::Write)
                .is_ok(),
            "env:read" => self.check_env_var(scope_trimmed).is_ok(),
            _ => rules.granted_permissions.contains(canon),
        }
    }

    fn check_explicit_scoped_grant_or_deny(
        &self,
        canon_domain: &str,
        scope_trimmed: &str,
    ) -> Option<bool> {
        let total_len = canon_domain
            .len()
            .checked_add(1)?
            .checked_add(scope_trimmed.len())?;
        let rules = self.rules();
        if total_len <= 256 {
            let mut stack = [0u8; 256];
            stack[..canon_domain.len()].copy_from_slice(canon_domain.as_bytes());
            stack[canon_domain.len()] = b':';
            stack[canon_domain.len() + 1..total_len].copy_from_slice(scope_trimmed.as_bytes());
            if let Ok(scoped_str) = std::str::from_utf8(&stack[..total_len]) {
                if is_permission_denied_in_set(&rules.denied_permissions, scoped_str) {
                    return Some(false);
                }
                return rules
                    .granted_permissions
                    .contains(scoped_str)
                    .then_some(true);
            }
        }
        let scoped_raw = format!("{canon_domain}:{scope_trimmed}");
        let scoped_canon = normalize_permission_id_cow(&scoped_raw);
        if is_permission_denied_in_set(&rules.denied_permissions, scoped_canon.as_ref()) {
            return Some(false);
        }
        rules
            .granted_permissions
            .contains(scoped_canon.as_ref())
            .then_some(true)
    }

    /// Sentinel-free permission check accepting either a 2-segment capability
    /// (`<namespace>:<action>`) or a 3-segment scoped capability
    /// (`<namespace>:<action>:<scope>`), rejecting empty segments and `"*"`.
    #[must_use]
    pub fn check_scoped_permission(&self, permission_id: &str) -> bool {
        let trimmed = permission_id.trim();
        if trimmed.contains('*') {
            return false;
        }
        let Some((domain, maybe_scope)) = split_permission_id(trimmed) else {
            return false;
        };
        match maybe_scope {
            Some(scope) => self.check_domain_scope(domain.as_ref(), scope),
            None => self.is_domain_active(domain.as_ref()),
        }
    }

    /// Checks whether a built-in or custom permission ID is granted.
    pub fn check_permission(&self, perm_id: &str) -> Result<(), PermissionError> {
        let trimmed = perm_id.trim();
        if trimmed.is_empty() || trimmed.contains('*') {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: trimmed.to_owned(),
                resource: perm_id.to_owned(),
                reason: "empty or wildcard permission ID is forbidden".to_owned(),
            });
        }
        let canonical = normalize_permission_id_cow(trimmed);
        let canon = canonical.as_ref();
        if let Some(target) = canon.strip_prefix("net:listen:") {
            return self.check_net_listen(NetListenTarget::new(target));
        }
        let rules = self.rules();
        if is_permission_denied_in_set(&rules.denied_permissions, canon) {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: canonical.into_owned(),
                resource: perm_id.to_owned(),
                reason: "explicitly denied by policy".to_owned(),
            });
        }
        let is_granted = match canon {
            "net:http" | "net:https" => {
                rules.granted_permissions.contains(canon)
                    || rules.granted_permissions.contains("net:connect")
            }
            _ => {
                rules.granted_permissions.contains(canon)
                    || (canon.starts_with("sys:exec:")
                        && rules.granted_permissions.contains("sys:exec"))
            }
        };
        if is_granted {
            Ok(())
        } else {
            Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: canonical.into_owned(),
                resource: perm_id.to_owned(),
                reason: "permission not granted".to_owned(),
            })
        }
    }

    /// `O(1)` zero-allocation boolean inbound listen check.
    #[must_use]
    pub fn allows_net_listen(&self, target: NetListenTarget<'_>) -> bool {
        self.eval_net_listen(target).is_ok()
    }

    /// Single-entry inbound `net:listen` check returning structured [`PermissionError`].
    pub fn check_net_listen(&self, target: NetListenTarget<'_>) -> Result<(), PermissionError> {
        self.eval_net_listen(target)
            .map_err(|deny| deny.into_error(&self.grant.plugin_id))
    }

    fn eval_net_listen<'a>(&self, target: NetListenTarget<'a>) -> Result<(), NetDeny<'a>> {
        let rules = self.rules();
        if target.port == Some(0) {
            return Err(NetDeny {
                permission: "net:listen",
                resource: NetDenyResource::Raw(target.host),
                reason: "port 0 is forbidden in listen check",
            });
        }
        let Some((bare_host, host_port, parsed_ip)) = parse_host_rule_fast(target.host) else {
            return Err(NetDeny {
                permission: "net:listen",
                resource: NetDenyResource::Raw(target.host),
                reason: "invalid listen host",
            });
        };
        if let (Some(hp), Some(p)) = (host_port, target.port)
            && hp != p
        {
            return Err(NetDeny {
                permission: "net:listen",
                resource: NetDenyResource::ConflictingPort(target.host, p),
                reason: "conflicting ports in listen target",
            });
        }
        let effective_port = target.port.or(host_port);
        let bare = bare_host.as_str();

        if is_permission_denied_in_set(&rules.denied_permissions, "net:listen") {
            return Err(NetDeny {
                permission: "net:listen",
                resource: NetDenyResource::HostPort(bare_host, effective_port),
                reason: "listen access explicitly denied by policy",
            });
        }

        if rules
            .compiled
            .denied_listen
            .matches_deny(bare, effective_port)
            || rules
                .compiled
                .denied_hosts
                .matches_deny(bare, effective_port)
        {
            return Err(NetDeny {
                permission: "net:listen",
                resource: NetDenyResource::HostPort(bare_host, effective_port),
                reason: "listen target explicitly denied by policy",
            });
        }

        if let Some(ip) = target.resolved_ip {
            let canonical_ip = canonicalize_ip_addr(ip);
            if rules
                .compiled
                .denied_listen
                .matches_ip_deny(canonical_ip, effective_port)
                || rules
                    .compiled
                    .denied_hosts
                    .matches_ip_deny(canonical_ip, effective_port)
            {
                return Err(NetDeny {
                    permission: "net:listen",
                    resource: NetDenyResource::HostPortIp(bare_host, effective_port, canonical_ip),
                    reason: "resolved listen IP explicitly denied by policy",
                });
            }
        }
        let is_private_host = is_private_hostname(bare)
            || parsed_ip.is_some_and(is_non_public_ip)
            || target.resolved_ip.is_some_and(is_non_public_ip);
        if is_private_host && !rules.allow_private_listen {
            return Err(NetDeny {
                permission: "net:private",
                resource: NetDenyResource::HostPort(bare_host, effective_port),
                reason: "private/loopback listen binding requires allow_private_listen",
            });
        }

        if rules
            .compiled
            .granted_listen
            .matches_allow(bare, effective_port)
        {
            Ok(())
        } else {
            Err(NetDeny {
                permission: "net:listen",
                resource: NetDenyResource::HostPort(bare_host, effective_port),
                reason: "listen target is not in plugin allowlist",
            })
        }
    }

    /// `O(1)` zero-allocation boolean outbound network check with accurate
    /// protocol derivation (`Some(true) -> net:https`, `Some(false) -> net:http`,
    /// `None -> net:connect`).
    #[must_use]
    pub fn allows_net_connect(&self, target: NetConnectTarget<'_>) -> bool {
        self.eval_net_connect(target).is_ok()
    }

    /// Single-entry outbound network check enforcing protocol-accurate
    /// `net:https` / `net:http` / `net:connect` denies, SSRF private/metadata
    /// IP blocking, `O(1)` host/IP deny rules, and `O(1)` host allowlists.
    pub fn check_net_connect(&self, target: NetConnectTarget<'_>) -> Result<(), PermissionError> {
        self.eval_net_connect(target)
            .map_err(|deny| deny.into_error(&self.grant.plugin_id))
    }

    fn eval_net_connect<'a>(&self, target: NetConnectTarget<'a>) -> Result<(), NetDeny<'a>> {
        let rules = self.rules();
        let protocol_perm = outbound_protocol_permission(target.is_https);

        if target.port == Some(0) {
            return Err(NetDeny {
                permission: protocol_perm,
                resource: NetDenyResource::Raw(target.host),
                reason: "port 0 is forbidden in connect check",
            });
        }
        if is_permission_denied_in_set(&rules.denied_permissions, protocol_perm) {
            return Err(NetDeny {
                permission: protocol_perm,
                resource: NetDenyResource::Fallback(target.host),
                reason: "outbound protocol access explicitly denied by policy",
            });
        }
        let Some((bare_host, host_port, parsed_ip)) = parse_host_rule_fast(target.host) else {
            return Err(NetDeny {
                permission: protocol_perm,
                resource: NetDenyResource::Fallback(target.host),
                reason: "invalid or empty connect host",
            });
        };

        if let (Some(hp), Some(p)) = (host_port, target.port)
            && hp != p
        {
            return Err(NetDeny {
                permission: protocol_perm,
                resource: NetDenyResource::ConflictingPort(target.host, p),
                reason: "conflicting ports in connect target",
            });
        }

        let bare = bare_host.as_str();
        let target_port = target
            .port
            .or(host_port)
            .or_else(|| target.is_https.map(|https| if https { 443 } else { 80 }));

        if let Some(ip) = target.resolved_ip
            && !rules.allow_private_net
            && is_non_public_ip(ip)
        {
            return Err(NetDeny {
                permission: "net:private",
                resource: NetDenyResource::HostPortIp(bare_host, target_port, ip),
                reason: "SSRF protection blocked private, loopback, or metadata IP",
            });
        }

        if !rules.allow_private_net
            && (is_private_hostname(bare) || parsed_ip.is_some_and(is_non_public_ip))
        {
            return Err(NetDeny {
                permission: "net:private",
                resource: NetDenyResource::HostPort(bare_host, target_port),
                reason: "SSRF protection blocked private, loopback, or local host",
            });
        }
        if rules.compiled.denied_hosts.matches_deny(bare, target_port) {
            return Err(NetDeny {
                permission: protocol_perm,
                resource: NetDenyResource::HostPort(bare_host, target_port),
                reason: "host explicitly denied by policy",
            });
        }

        if let Some(ip) = target.resolved_ip {
            let canonical_ip = canonicalize_ip_addr(ip);
            if rules
                .compiled
                .denied_hosts
                .matches_ip_deny(canonical_ip, target_port)
            {
                return Err(NetDeny {
                    permission: protocol_perm,
                    resource: NetDenyResource::HostPortIp(bare_host, target_port, canonical_ip),
                    reason: "resolved IP explicitly denied by policy",
                });
            }
        }

        if rules
            .compiled
            .granted_hosts
            .matches_allow(bare, target_port)
        {
            Ok(())
        } else {
            Err(NetDeny {
                permission: protocol_perm,
                resource: NetDenyResource::HostPort(bare_host, target_port),
                reason: "host is not in plugin allowlist",
            })
        }
    }

    /// Returns `true` in `O(1)` if this checker has at least one non-denied
    /// inbound IP listen grant usable under `allow_private_listen`.
    #[inline]
    #[must_use]
    pub fn has_usable_listen_ip_grant(&self) -> bool {
        self.rules().compiled.has_usable_listen_ip_grant
    }

    /// Returns `true` in `O(1)` if this checker has at least one non-denied
    /// outbound IP connect grant usable under `allow_private_net` and active
    /// outbound connect permissions.
    #[inline]
    #[must_use]
    pub fn has_usable_outbound_ip_grant(&self) -> bool {
        let rules = self.rules();
        !is_permission_denied_in_set(&rules.denied_permissions, "net:connect")
            && rules.granted_permissions.contains("net:connect")
            && rules.compiled.has_usable_outbound_ip_grant
    }

    /// Returns `true` in `O(1)` zero-allocation if `(ip, port)` is blocked
    /// by `denied_hosts`.
    #[inline]
    #[must_use]
    pub fn is_outbound_ip_denied(&self, ip: IpAddr, port: Option<u16>) -> bool {
        self.rules().compiled.denied_hosts.matches_ip_deny(ip, port)
    }

    /// Returns `true` in `O(1)` zero-allocation if raw socket outbound connect
    /// to `(ip, port)` is permitted under `net:connect`, SSRF policy, and
    /// explicit IP rules in `granted_hosts` / `denied_hosts`.
    #[must_use]
    pub fn allows_outbound_ip(&self, ip: IpAddr, port: u16) -> bool {
        if port == 0 {
            return false;
        }
        let rules = self.rules();
        if is_permission_denied_in_set(&rules.denied_permissions, "net:connect") {
            return false;
        }
        if !rules.granted_permissions.contains("net:connect") {
            return false;
        }
        if is_non_public_ip(ip) && !rules.allow_private_net {
            return false;
        }
        if rules.compiled.denied_hosts.matches_ip_deny(ip, Some(port)) {
            return false;
        }
        rules
            .compiled
            .granted_hosts
            .matches_ip_allow(ip, Some(port))
    }

    /// Returns `true` in `O(1)` zero-allocation if inbound socket bind/listen
    /// on `(ip, port)` (`None` for ephemeral port `0`) is permitted.
    #[must_use]
    pub fn allows_net_listen_ip(&self, ip: IpAddr, port: Option<u16>) -> bool {
        if port == Some(0) {
            return false;
        }
        let rules = self.rules();
        if is_permission_denied_in_set(&rules.denied_permissions, "net:listen") {
            return false;
        }
        if rules.compiled.denied_hosts.matches_ip_deny(ip, port)
            || rules.compiled.denied_listen.matches_ip_deny(ip, port)
        {
            return false;
        }
        if is_non_public_ip(ip) && !rules.allow_private_listen {
            return false;
        }
        rules.compiled.granted_listen.matches_ip_allow(ip, port)
    }

    /// Checks filesystem access against the plugin's pre-normalized scoped
    /// container directories (`data_dir`, `cache_dir`, `tmp_dir`) and
    /// pre-normalized allowed host roots, performing **only 1** path
    /// resolution on `path` itself and returning [`CheckedFsPath`].
    pub fn check_fs_path(
        &self,
        path: &Path,
        mode: FsAccessMode,
    ) -> Result<CheckedFsPath, PermissionError> {
        let rules = self.rules();
        let perm = mode.permission_id();
        if is_permission_denied_in_set(&rules.denied_permissions, perm) {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: perm.to_owned(),
                resource: path.display().to_string(),
                reason: "filesystem access explicitly denied by policy".to_owned(),
            });
        }

        let resolved =
            resolve_with_symlink_check(path).map_err(|reason| PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: perm.to_owned(),
                resource: path.display().to_string(),
                reason: reason.to_owned(),
            })?;

        if let Some(ref roots) = self.resolved_container_roots {
            for norm_root in roots {
                if confined_path_starts_with(&resolved, norm_root) {
                    return Ok(CheckedFsPath {
                        resolved,
                        matched_root: norm_root.clone(),
                    });
                }
            }
        }

        let allowed_roots = match mode {
            FsAccessMode::Write => &rules.compiled.resolved_granted_write_paths,
            FsAccessMode::Read => &rules.compiled.resolved_granted_paths,
        };
        for norm_root in allowed_roots.iter() {
            if confined_path_starts_with(&resolved, norm_root) {
                if mode.is_write() && !rules.granted_permissions.contains("fs:write") {
                    return Err(PermissionError::Denied {
                        plugin_id: self.grant.plugin_id.clone(),
                        permission: "fs:write".to_owned(),
                        resource: path.display().to_string(),
                        reason:
                            "write access outside container dirs requires `fs:write` permission"
                                .to_owned(),
                    });
                }
                if !mode.is_write() && !rules.granted_permissions.contains("fs:read") {
                    return Err(PermissionError::Denied {
                        plugin_id: self.grant.plugin_id.clone(),
                        permission: "fs:read".to_owned(),
                        resource: path.display().to_string(),
                        reason: "read access outside container dirs requires `fs:read` permission"
                            .to_owned(),
                    });
                }
                return Ok(CheckedFsPath {
                    resolved,
                    matched_root: norm_root.clone(),
                });
            }
        }

        Err(PermissionError::Denied {
            plugin_id: self.grant.plugin_id.clone(),
            permission: perm.to_owned(),
            resource: path.display().to_string(),
            reason: "path escapes plugin container directories and allowed roots".to_owned(),
        })
    }

    /// Checks environment variable read access (deny-by-default).
    pub fn check_env_var(&self, key: &str) -> Result<(), PermissionError> {
        let rules = self.rules();
        if is_permission_denied_in_set(&rules.denied_permissions, "env:read") {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "env:read".to_owned(),
                resource: key.to_owned(),
                reason: "env access explicitly denied by policy".to_owned(),
            });
        }
        if rules.granted_env.contains(key) {
            Ok(())
        } else {
            Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "env:read".to_owned(),
                resource: key.to_owned(),
                reason: "environment variable not in plugin allowlist".to_owned(),
            })
        }
    }

    /// Checks an already-decoded OS filesystem path for a JS module import
    /// without re-running URL percent-decoding, rejecting non-UTF-8 paths
    /// without lossy `U+FFFD` replacement.
    pub fn check_module_path(
        &self,
        path: &Path,
        plugin_root: &Path,
    ) -> Result<(), PermissionError> {
        let deny = |reason: &str| PermissionError::Denied {
            plugin_id: self.grant.plugin_id.clone(),
            permission: "js:module-import".to_owned(),
            resource: path.display().to_string(),
            reason: reason.to_owned(),
        };

        let Some(path_str) = path.to_str() else {
            return Err(deny("JS module path must be valid UTF-8"));
        };
        #[cfg(not(windows))]
        let has_forbidden_sep = path_str.contains('\\');
        #[cfg(windows)]
        let has_forbidden_sep = false;
        if path_str.is_empty()
            || has_forbidden_sep
            || path_str
                .chars()
                .any(|c| c.is_control() || is_bidi_control(c))
        {
            return Err(deny(
                "JS module path is empty or contains forbidden characters",
            ));
        }
        let root = resolve_with_symlink_check(plugin_root).map_err(deny)?;
        let target = resolve_with_symlink_check(path).map_err(deny)?;
        if confined_path_starts_with(&target, &root) {
            Ok(())
        } else {
            Err(deny("JS module import escapes plugin package root"))
        }
    }

    /// Checks a JS `ModuleLoader` specifier (`file://...`, relative path, or
    /// bare package-relative specifier), enforcing segment-exact `"."` / `".."`
    /// confinement and rejecting non-UTF-8 paths.
    pub fn check_module_import(
        &self,
        specifier: &str,
        plugin_root: &Path,
    ) -> Result<(), PermissionError> {
        let deny = |reason: &str| PermissionError::Denied {
            plugin_id: self.grant.plugin_id.clone(),
            permission: "js:module-import".to_owned(),
            resource: specifier.to_owned(),
            reason: reason.to_owned(),
        };

        if specifier.is_empty()
            || specifier.contains('\\')
            || specifier
                .chars()
                .any(|c| c.is_control() || is_bidi_control(c))
        {
            return Err(deny("JS module specifier contains forbidden characters"));
        }

        let root = resolve_with_symlink_check(plugin_root).map_err(deny)?;

        if let Some(colon_idx) = specifier.find(':') {
            let before_colon = &specifier[..colon_idx];
            if !before_colon.contains('/') {
                if !before_colon.eq_ignore_ascii_case("file") {
                    return Err(deny("JS module import forbids non-file URL schemes"));
                }
                let parsed = url::Url::parse(specifier)
                    .map_err(|_| deny("malformed file:// module specifier"))?;
                if parsed.scheme() != "file" {
                    return Err(deny("JS module import forbids non-file URL schemes"));
                }
                if let Some(host) = parsed.host_str()
                    && !host.is_empty()
                    && !host.eq_ignore_ascii_case("localhost")
                {
                    return Err(deny(
                        "file:// module specifier must not specify remote authority",
                    ));
                }
                let file_path = parsed
                    .to_file_path()
                    .map_err(|()| deny("malformed file:// module specifier path"))?;
                let Some(path_str) = file_path.to_str() else {
                    return Err(deny(
                        "percent-decoded file:// module path must be valid UTF-8",
                    ));
                };
                #[cfg(not(windows))]
                let has_forbidden_sep = path_str.contains('\\');
                #[cfg(windows)]
                let has_forbidden_sep = false;
                if has_forbidden_sep
                    || path_str
                        .chars()
                        .any(|c| c.is_control() || is_bidi_control(c))
                {
                    return Err(deny(
                        "percent-decoded file:// module path contains forbidden characters",
                    ));
                }
                let target = resolve_with_symlink_check(&file_path).map_err(deny)?;
                if confined_path_starts_with(&target, &root) {
                    return Ok(());
                }
                return Err(deny("JS module import escapes plugin package root"));
            }
        }

        if specifier.starts_with('/') {
            return Err(deny("JS module specifier contains forbidden absolute path"));
        }

        let raw_path_part = specifier.split(['?', '#']).next().unwrap_or(specifier);
        let decoded = percent_decode_path(raw_path_part).map_err(deny)?;
        if decoded.contains('\\')
            || decoded
                .chars()
                .any(|c| c.is_control() || is_bidi_control(c))
        {
            return Err(deny(
                "percent-decoded JS module specifier contains forbidden characters",
            ));
        }
        if decoded.starts_with('/') {
            return Err(deny(
                "percent-decoded JS module specifier contains forbidden absolute path",
            ));
        }
        if let Some(colon_idx) = decoded.find(':')
            && !decoded[..colon_idx].contains('/')
        {
            return Err(deny(
                "percent-decoded JS module specifier contains forbidden URL scheme",
            ));
        }

        let first_seg = decoded.split('/').next().unwrap_or("");
        if !matches!(first_seg, "." | "..") && decoded.split('/').any(|seg| seg == "..") {
            return Err(deny("JS module specifier contains forbidden traversal"));
        }
        let candidate = root.join(&decoded);
        let target = resolve_with_symlink_check(&candidate).map_err(deny)?;
        if !confined_path_starts_with(&target, &root) {
            return Err(deny("JS module import escapes plugin package root"));
        }
        Ok(())
    }

    fn resolve_audit_fs_target(&self, target: &str) -> Option<PathBuf> {
        let parsed = FsPathTarget::parse(target).ok()?;
        if let Some((kind, subpath)) = parsed.container() {
            let dirs = self.grant.container_dirs.as_ref()?;
            let base = dirs.get(kind);
            return Some(match subpath {
                Some(rel) => base.join(rel),
                None => base.to_path_buf(),
            });
        }
        if parsed.as_path().is_absolute() {
            Some(parsed.into_path_buf())
        } else {
            None
        }
    }

    /// Renders a localized, ANSI-sanitized audit report for all permissions
    /// declared in `entitlements` (both `required` and `optional`).
    #[must_use]
    pub fn audit_entitlements(
        &self,
        entitlements: &PermissionEntitlements,
        locale: &str,
    ) -> Vec<PermissionAuditItem> {
        let mut items = Vec::new();
        for req in entitlements
            .required
            .iter()
            .chain(entitlements.optional.iter())
        {
            let desc = req.reason().resolve(locale);
            match req {
                PermissionRequirement::Custom { targets, .. } => {
                    for target in targets {
                        items.push(PermissionAuditItem {
                            id: target.clone(),
                            level: PermissionLevel::Dangerous,
                            description: desc.clone(),
                            granted: self.check_scoped_permission(target),
                        });
                    }
                }
                PermissionRequirement::FsRead { targets, .. } => {
                    let granted = !targets.is_empty()
                        && targets.iter().all(|target| {
                            self.resolve_audit_fs_target(target)
                                .is_some_and(|resolved| {
                                    self.check_fs_path(&resolved, FsAccessMode::Read).is_ok()
                                })
                        });
                    items.push(PermissionAuditItem {
                        id: req.domain().to_owned(),
                        level: PermissionLevel::Normal,
                        description: desc,
                        granted,
                    });
                }
                PermissionRequirement::FsWrite { targets, .. } => {
                    let granted = !targets.is_empty()
                        && targets.iter().all(|target| {
                            self.resolve_audit_fs_target(target)
                                .is_some_and(|resolved| {
                                    self.check_fs_path(&resolved, FsAccessMode::Write).is_ok()
                                })
                        });
                    items.push(PermissionAuditItem {
                        id: req.domain().to_owned(),
                        level: PermissionLevel::Dangerous,
                        description: desc,
                        granted,
                    });
                }
                PermissionRequirement::NetConnect {
                    targets,
                    allow_private_ips,
                    ..
                } => {
                    let granted = (!*allow_private_ips || self.rules().allow_private_net)
                        && !targets.is_empty()
                        && targets
                            .iter()
                            .all(|target| self.allows_net_connect(NetConnectTarget::new(target)));
                    items.push(PermissionAuditItem {
                        id: req.domain().to_owned(),
                        level: PermissionLevel::Dangerous,
                        description: desc,
                        granted,
                    });
                }
                PermissionRequirement::NetListen { targets, .. } => {
                    let granted = !targets.is_empty()
                        && targets
                            .iter()
                            .all(|target| self.allows_net_listen(NetListenTarget::new(target)));
                    items.push(PermissionAuditItem {
                        id: req.domain().to_owned(),
                        level: PermissionLevel::Dangerous,
                        description: desc,
                        granted,
                    });
                }
                PermissionRequirement::EnvRead { targets, .. } => {
                    let granted = !targets.is_empty()
                        && targets
                            .iter()
                            .all(|target| self.check_env_var(target).is_ok());
                    items.push(PermissionAuditItem {
                        id: req.domain().to_owned(),
                        level: PermissionLevel::Dangerous,
                        description: desc,
                        granted,
                    });
                }
                PermissionRequirement::SysExec { targets, .. } => {
                    let granted = !targets.is_empty()
                        && targets
                            .iter()
                            .all(|target| self.check_domain_scope("sys:exec", target.trim()));
                    items.push(PermissionAuditItem {
                        id: req.domain().to_owned(),
                        level: PermissionLevel::Dangerous,
                        description: desc,
                        granted,
                    });
                }
            }
        }
        items
    }
}

#[cfg(not(verus))]
impl CallerPermissionCheck for PermissionChecker {
    fn has_permission(&self, caller_plugin_id: &str, permission_id: &str) -> bool {
        if caller_plugin_id != self.grant.plugin_id {
            return false;
        }
        self.check_scoped_permission(permission_id)
    }
}

#[cfg(not(verus))]
fn percent_decode_path(input: &str) -> Result<String, &'static str> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err("incomplete percent-encoding in module specifier");
            }
            let hi = (bytes[i + 1] as char)
                .to_digit(16)
                .ok_or("invalid hex in percent-encoding")?;
            let lo = (bytes[i + 2] as char)
                .to_digit(16)
                .ok_or("invalid hex in percent-encoding")?;
            let decoded = ((hi << 4) | lo) as u8;
            if decoded == 0 {
                return Err("NUL byte forbidden in module specifier");
            }
            out.push(decoded);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "invalid UTF-8 in percent-decoded module specifier")
}

#[cfg(not(verus))]
thread_local! {
    static PATH_RESOLUTION_COUNTER: Cell<usize> = const { Cell::new(0) };
}

/// Measures the exact number of `resolve_with_symlink_check` filesystem path
/// resolutions executed on the current thread while running `f`.
#[doc(hidden)]
#[cfg(not(verus))]
pub fn count_path_resolutions<R>(f: impl FnOnce() -> R) -> (R, usize) {
    let start = PATH_RESOLUTION_COUNTER.with(Cell::get);
    let out = f();
    let end = PATH_RESOLUTION_COUNTER.with(Cell::get);
    (out, end.saturating_sub(start))
}

#[cfg(not(verus))]
fn resolve_with_symlink_check(path: &Path) -> Result<PathBuf, &'static str> {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::io::ErrorKind;
    use std::path::Prefix;

    PATH_RESOLUTION_COUNTER.with(|c| c.set(c.get().saturating_add(1)));

    if !path.is_absolute() {
        return Err("sandbox filesystem path must be absolute");
    }

    #[derive(Clone)]
    enum Step {
        Prefix(OsString),
        RootDir,
        ParentDir,
        Normal(OsString),
    }

    let push_components = |p: &Path,
                           queue: &mut VecDeque<Step>,
                           front: bool|
     -> Result<(), &'static str> {
        let mut items = Vec::new();
        for comp in p.components() {
            match comp {
                Component::Prefix(pre) => match pre.kind() {
                    Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                        let normalized = format!("{}:", (drive as char).to_ascii_uppercase());
                        items.push(Step::Prefix(OsString::from(normalized)));
                    }
                    Prefix::UNC(..)
                    | Prefix::VerbatimUNC(..)
                    | Prefix::DeviceNS(..)
                    | Prefix::Verbatim(..) => {
                        return Err("sandbox filesystem path must not use UNC or device prefixes");
                    }
                },
                Component::RootDir => items.push(Step::RootDir),
                Component::CurDir => {}
                Component::ParentDir => items.push(Step::ParentDir),
                Component::Normal(s) => items.push(Step::Normal(s.to_os_string())),
            }
        }
        if front {
            for item in items.into_iter().rev() {
                queue.push_front(item);
            }
        } else {
            for item in items {
                queue.push_back(item);
            }
        }
        Ok(())
    };

    let mut queue = VecDeque::new();
    push_components(path, &mut queue, false)?;

    let mut resolved = PathBuf::new();
    let mut hops = 0usize;
    const MAX_SYMLINK_HOPS: usize = 32;

    while let Some(step) = queue.pop_front() {
        match step {
            Step::Prefix(pre) => resolved.push(pre),
            Step::RootDir => resolved.push(Path::new(std::path::MAIN_SEPARATOR_STR)),
            Step::ParentDir => {
                resolved.pop();
            }
            Step::Normal(name) => {
                resolved.push(&name);
                match std::fs::symlink_metadata(&resolved) {
                    Ok(meta) if is_symlink_or_reparse(&meta) => {
                        hops += 1;
                        if hops > MAX_SYMLINK_HOPS {
                            return Err("symlink loop detected while resolving sandbox path");
                        }
                        let target = std::fs::read_link(&resolved)
                            .map_err(|_| "failed to read symlink target")?;
                        resolved.pop();
                        if target.is_absolute() {
                            resolved.clear();
                        }
                        push_components(&target, &mut queue, true)?;
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(_) => {
                        return Err("failed to inspect sandbox path metadata");
                    }
                }
            }
        }
    }

    Ok(resolved)
}

#[cfg(all(test, not(verus)))]
mod tests;
