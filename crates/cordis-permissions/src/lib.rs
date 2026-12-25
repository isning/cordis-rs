//! Fail-closed runtime permission engine, SSRF/path confinement guards, and
//! host-owned policy interner for Cordis plugins.
//!
//! Precedence order during policy compilation is strictly:
//! `deny > allow > lock > preset` (`Restricted` / `Standard` / `Trusted`).
//!
//! All pure contract DTOs and validators are re-exported from
//! [`cordis_permissions_contract`] as a single source of truth.

#![warn(missing_docs)]

use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Weak};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use cordis_permissions_contract::*;

/// Security preset governing the default capability baseline for a plugin.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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
pub struct PermissionLockEntry {
    /// Canonical plugin ID.
    #[serde(default)]
    pub plugin_id: String,
    /// Content digest of the approved plugin artifact (e.g. `sha256:...`).
    #[serde(default)]
    pub artifact_digest: String,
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

/// Difference between a previously approved permission set and a candidate
/// upgrade, used to detect silent privilege escalation on plugin updates or
/// hot-reload.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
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
}

impl PermissionUpgradeDiff {
    /// Returns `true` if the candidate requests any capability not present in
    /// the previously approved baseline.
    pub fn requires_reapproval(&self) -> bool {
        !self.added_permissions.is_empty()
            || !self.added_hosts.is_empty()
            || !self.added_env.is_empty()
            || !self.added_paths.is_empty()
            || self.escalated_private_ips
            || self.escalated_private_listen
    }
}

/// Collection of approved [`PermissionLockEntry`] records keyed by plugin ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionLockfile {
    /// Lockfile schema version.
    #[serde(default = "default_lockfile_version")]
    pub schema_version: u32,
    /// Per-plugin approved entries keyed by canonical plugin ID.
    #[serde(default)]
    pub plugins: BTreeMap<String, PermissionLockEntry>,
}

const fn default_lockfile_version() -> u32 {
    PERMISSIONS_SCHEMA_VERSION
}

impl Default for PermissionLockfile {
    fn default() -> Self {
        Self::new()
    }
}

impl PermissionLockfile {
    /// Creates an empty [`PermissionLockfile`].
    pub fn new() -> Self {
        Self {
            schema_version: PERMISSIONS_SCHEMA_VERSION,
            plugins: BTreeMap::new(),
        }
    }

    /// Computes the privilege-escalation diff for `plugin_id` between its
    /// currently locked entry (if any) and `requested`.
    pub fn diff_upgrade(
        &self,
        plugin_id: &str,
        requested: &PermissionLockEntry,
    ) -> PermissionUpgradeDiff {
        diff_lock_entries(self.plugins.get(plugin_id), requested)
    }
}

fn normalize_fs_scope_rule(rule: &FsScopeRule) -> FsScopeRule {
    FsScopeRule {
        mode: rule.mode,
        path: normalize_lexical_path(&rule.path),
    }
}

/// Computes the privilege-escalation diff between an optional previous
/// [`PermissionLockEntry`] and a `requested` entry.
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
        .map(normalize_fs_scope_rule)
        .collect();

    let Some(prev) = previous else {
        return PermissionUpgradeDiff {
            added_permissions: req_perms,
            added_hosts: req_hosts,
            added_env: requested.approved_env.clone(),
            added_paths: req_paths,
            escalated_private_ips: requested.allow_private_ips,
            escalated_private_listen: requested.allow_private_listen,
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
        .map(normalize_fs_scope_rule)
        .collect();

    PermissionUpgradeDiff {
        added_permissions: req_perms.difference(&prev_perms).cloned().collect(),
        added_hosts: req_hosts.difference(&prev_hosts).cloned().collect(),
        added_env: requested
            .approved_env
            .difference(&prev.approved_env)
            .cloned()
            .collect(),
        added_paths: req_paths.difference(&prev_paths).cloned().collect(),
        escalated_private_ips: !prev.allow_private_ips && requested.allow_private_ips,
        escalated_private_listen: !prev.allow_private_listen && requested.allow_private_listen,
    }
}

/// Builds a canonical [`PermissionLockEntry`] from manifest `entitlements`,
/// covering both `required` and `optional` declarations.
///
/// Expands `custom` targets (`<provider>:<perm>`) into `approved_permissions`,
/// records target-scoped `sys:exec:<target>` and `net:listen:<target>` entries,
/// and emits typed [`FsScopeRule`] entries for filesystem requirements.
pub fn lock_entry_from_entitlements(
    plugin_id: impl Into<String>,
    artifact_digest: impl Into<String>,
    entitlements: &PermissionEntitlements,
) -> PermissionLockEntry {
    let mut entry = PermissionLockEntry {
        plugin_id: plugin_id.into(),
        artifact_digest: artifact_digest.into(),
        ..Default::default()
    };

    for req in entitlements.required.iter().chain(entitlements.optional.iter()) {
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
                            || bare_host
                                .parse::<IpAddr>()
                                .is_ok_and(is_private_or_metadata_ip))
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
                    entry.approved_env.insert(target.clone());
                }
            }
            PermissionRequirement::FsRead { targets, .. } => {
                entry.approved_permissions.insert("fs:read".to_owned());
                for target in targets {
                    entry.approved_paths.insert(FsScopeRule::read(
                        normalize_lexical_path(Path::new(target)),
                    ));
                }
            }
            PermissionRequirement::FsWrite { targets, .. } => {
                entry.approved_permissions.insert("fs:write".to_owned());
                for target in targets {
                    entry.approved_paths.insert(FsScopeRule::write(
                        normalize_lexical_path(Path::new(target)),
                    ));
                }
            }
            PermissionRequirement::SysExec { targets, .. } => {
                if targets.is_empty() {
                    entry.approved_permissions.insert("sys:exec".to_owned());
                } else {
                    for target in targets {
                        entry
                            .approved_permissions
                            .insert(format!("sys:exec:{}", target.trim()));
                    }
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

    entry
}

/// Structured error returned when a permission check fails or manifest
/// entitlements violate security invariants.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum PermissionError {
    /// Invalid plugin ID or entitlement manifest (e.g. namespace squatting or wildcard).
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
        /// Permission identifier (e.g. `net:https`, `fs:read`, `db.sqlite:write`).
        permission: String,
        /// Target resource (host, path, env var, module specifier).
        resource: String,
        /// Human-readable denial reason.
        reason: String,
    },
}

/// Immutable, deduplicated permission rule profile shared across plugins with
/// identical compiled capabilities.
///
/// Compiled host/listen matchers are embedded directly inside this struct so
/// interning a rule profile deduplicates both rule sets and compiled matchers
/// in a single allocation with zero secondary global cache.
#[derive(Clone, Debug)]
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

impl Default for SharedPermissionRules {
    fn default() -> Self {
        Self::build(
            PermissionPreset::Restricted,
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            false,
            false,
        )
    }
}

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

impl Eq for SharedPermissionRules {}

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

impl SharedPermissionRules {
    #[allow(clippy::too_many_arguments)]
    fn build(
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
    ) -> Self {
        let compiled = CompiledHostRules::compile(
            &granted_hosts,
            &denied_hosts,
            &granted_permissions,
            &denied_permissions,
        );
        Self {
            preset,
            granted_permissions,
            denied_permissions,
            granted_hosts,
            denied_hosts,
            granted_env,
            granted_paths,
            granted_write_paths,
            allow_private_net,
            allow_private_listen,
            compiled,
        }
    }

    /// Active preset used during compilation.
    pub fn preset(&self) -> PermissionPreset {
        self.preset
    }

    /// Granted permission IDs (built-in and custom).
    pub fn granted_permissions(&self) -> &BTreeSet<String> {
        &self.granted_permissions
    }

    /// Explicitly denied permission IDs (always override grants).
    pub fn denied_permissions(&self) -> &BTreeSet<String> {
        &self.denied_permissions
    }

    /// Granted exact outbound network hosts.
    pub fn granted_hosts(&self) -> &BTreeSet<String> {
        &self.granted_hosts
    }

    /// Explicitly denied outbound network hosts.
    pub fn denied_hosts(&self) -> &BTreeSet<String> {
        &self.denied_hosts
    }

    /// Granted environment variable names.
    pub fn granted_env(&self) -> &BTreeSet<String> {
        &self.granted_env
    }

    /// Granted read-accessible host filesystem roots beyond `container_dirs`.
    pub fn granted_paths(&self) -> &BTreeSet<PathBuf> {
        &self.granted_paths
    }

    /// Granted write-accessible host filesystem roots beyond `container_dirs`.
    pub fn granted_write_paths(&self) -> &BTreeSet<PathBuf> {
        &self.granted_write_paths
    }

    /// Whether private/loopback/link-local IPs are allowed for outbound `net:connect`.
    pub fn allow_private_net(&self) -> bool {
        self.allow_private_net
    }

    /// Whether private/loopback/link-local IPs are allowed for inbound `net:listen`.
    pub fn allow_private_listen(&self) -> bool {
        self.allow_private_listen
    }
}

fn hash_permission_rules(rules: &SharedPermissionRules) -> u64 {
    let mut hasher = DefaultHasher::new();
    rules.hash(&mut hasher);
    hasher.finish()
}

/// Ref-counted slot wrapping a [`SharedPermissionRules`] profile inside a
/// host-owned [`PermissionPolicyInterner`].
///
/// Dropping the last strong reference deterministically removes the weak entry
/// from its owning [`PermissionPolicyInterner`] by pointer identity without
/// calling `Weak::upgrade()` on any slot.
#[derive(Debug)]
pub struct InternedRulesSlot {
    rules: SharedPermissionRules,
    hash: u64,
    owner: Weak<PermissionPolicyInterner>,
}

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
    pub fn rules(&self) -> &SharedPermissionRules {
        &self.rules
    }
}

impl PartialEq for InternedRulesSlot {
    fn eq(&self, other: &Self) -> bool {
        self.rules == other.rules
    }
}

impl Eq for InternedRulesSlot {}

impl Drop for InternedRulesSlot {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.upgrade() {
            owner.remove_slot(self.hash, self as *const Self);
        }
    }
}

const INITIAL_SWEEP_WATERMARK: usize = 64;

#[derive(Debug)]
struct InternerState {
    buckets: HashMap<u64, Vec<Weak<InternedRulesSlot>>>,
    next_sweep_len: usize,
}

impl Default for InternerState {
    fn default() -> Self {
        Self {
            buckets: HashMap::new(),
            next_sweep_len: INITIAL_SWEEP_WATERMARK,
        }
    }
}

/// Host-owned weak-interning table that deduplicates identical
/// [`SharedPermissionRules`] profiles across plugins and deterministically
/// reclaims entries when the last strong reference drops.
///
/// Deadlock-free by construction:
/// - [`Self::intern`] declares `drop_after_unlock` **before** acquiring the
///   table mutex so zero `Arc<InternedRulesSlot>` values ever drop while the
///   mutex is held.
/// - [`InternedRulesSlot::drop`] removes its own entry by exact pointer
///   equality (`Weak::as_ptr`) and never calls `Weak::upgrade()` on any slot.
#[derive(Debug, Default)]
pub struct PermissionPolicyInterner {
    // Level 1 crate intentionally avoids `parking_lot` to keep its dependency
    // footprint minimal; this lock is short-lived and never held across `.await`
    // or `InternedRulesSlot::drop`.
    #[allow(clippy::disallowed_types)]
    state: std::sync::Mutex<InternerState>,
}

impl PermissionPolicyInterner {
    /// Creates a new host-owned `Arc<PermissionPolicyInterner>`.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Interns `rules`, returning an existing `Arc<InternedRulesSlot>` when an
    /// identical live profile is already present, or inserting a new weak
    /// reference otherwise.
    pub fn intern(self: &Arc<Self>, rules: SharedPermissionRules) -> Arc<InternedRulesSlot> {
        let hash = hash_permission_rules(&rules);
        // Declared BEFORE locking `self.state` so Rust's reverse-declaration
        // drop order guarantees the MutexGuard is always released before any
        // upgraded `Arc<InternedRulesSlot>` can drop and re-enter `remove_slot`.
        let mut drop_after_unlock: Vec<Arc<InternedRulesSlot>> = Vec::new();

        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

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
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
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
        container_dirs: ContainerDirs,
    ) -> Result<PermissionGrant, PermissionError> {
        PermissionGrant::compile_with_interner(
            plugin_id,
            entitlements,
            lock_entry,
            policy,
            container_dirs,
            self,
        )
    }

    /// Compiles and interns a [`PermissionChecker`] inside this host interner.
    pub fn compile_checker(
        self: &Arc<Self>,
        plugin_id: impl Into<String>,
        entitlements: &PermissionEntitlements,
        lock_entry: Option<&PermissionLockEntry>,
        policy: &PermissionPolicyConfig,
        container_dirs: ContainerDirs,
    ) -> Result<PermissionChecker, PermissionError> {
        let grant = self.compile_grant(
            plugin_id,
            entitlements,
            lock_entry,
            policy,
            container_dirs,
        )?;
        Ok(PermissionChecker::new(grant))
    }

    /// Compiles and interns a [`PluginAuthority`] inside this host interner.
    pub fn compile_authority(
        self: &Arc<Self>,
        plugin_id: impl Into<String>,
        entitlements: &PermissionEntitlements,
        lock_entry: Option<&PermissionLockEntry>,
        policy: &PermissionPolicyConfig,
        container_dirs: ContainerDirs,
    ) -> Result<PluginAuthority, PermissionError> {
        let checker = self.compile_checker(
            plugin_id,
            entitlements,
            lock_entry,
            policy,
            container_dirs,
        )?;
        Ok(PluginAuthority::new(Arc::new(checker)))
    }

    /// Returns the number of live deduplicated rule profiles currently tracked.
    pub fn live_entry_count(&self) -> usize {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .buckets
            .values()
            .flat_map(|bucket| bucket.iter())
            .filter(|weak| weak.strong_count() > 0)
            .count()
    }

    /// Returns the total number of weak slots currently stored.
    pub fn total_slot_count(&self) -> usize {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.buckets.values().map(Vec::len).sum()
    }

    /// Returns the number of hash buckets currently allocated in the table.
    pub fn bucket_count(&self) -> usize {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.buckets.len()
    }
}

/// Immutable compiled grant set for a single plugin generation.
///
/// Separates per-plugin identity (`plugin_id`, `container_dirs`) from the
/// deduplicated [`SharedPermissionRules`] profile so hundreds or thousands of
/// plugins sharing identical rules reuse a single allocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionGrant {
    plugin_id: String,
    container_dirs: ContainerDirs,
    slot: Arc<InternedRulesSlot>,
}

impl PermissionGrant {
    /// Compiles a fail-closed [`PermissionGrant`] from validated manifest
    /// `entitlements`, optional `lock_entry`, operator `policy`, and
    /// `container_dirs` using strict `deny > allow > lock > preset` precedence
    /// without interning into a shared table.
    pub fn compile(
        plugin_id: impl Into<String>,
        entitlements: &PermissionEntitlements,
        lock_entry: Option<&PermissionLockEntry>,
        policy: &PermissionPolicyConfig,
        container_dirs: ContainerDirs,
    ) -> Result<Self, PermissionError> {
        let (plugin_id, rules) =
            compile_rules(plugin_id.into(), entitlements, lock_entry, policy)?;
        Ok(Self {
            plugin_id,
            container_dirs,
            slot: Arc::new(InternedRulesSlot::standalone(rules)),
        })
    }

    /// Compiles a fail-closed [`PermissionGrant`] and interns its
    /// [`SharedPermissionRules`] inside the host-owned `interner`.
    pub fn compile_with_interner(
        plugin_id: impl Into<String>,
        entitlements: &PermissionEntitlements,
        lock_entry: Option<&PermissionLockEntry>,
        policy: &PermissionPolicyConfig,
        container_dirs: ContainerDirs,
        interner: &Arc<PermissionPolicyInterner>,
    ) -> Result<Self, PermissionError> {
        let (plugin_id, rules) =
            compile_rules(plugin_id.into(), entitlements, lock_entry, policy)?;
        let slot = interner.intern(rules);
        Ok(Self {
            plugin_id,
            container_dirs,
            slot,
        })
    }

    /// Constructs a maximally restrictive, deny-all [`PermissionGrant`] with
    /// zero network, zero host FS, zero env, and zero custom permissions.
    pub fn restricted_deny_all(
        plugin_id: impl Into<String>,
        container_dirs: ContainerDirs,
    ) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            container_dirs,
            slot: Arc::new(InternedRulesSlot::standalone(
                SharedPermissionRules::default(),
            )),
        }
    }

    /// Constructs a [`PermissionGrant`] from pre-interned parts.
    pub fn from_slot(
        plugin_id: impl Into<String>,
        container_dirs: ContainerDirs,
        slot: Arc<InternedRulesSlot>,
    ) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            container_dirs,
            slot,
        }
    }

    /// Computes the privilege-escalation diff from `self` (active generation)
    /// to `candidate` (hot-reload or upgrade generation).
    pub fn diff_upgrade(&self, candidate: &PermissionGrant) -> PermissionUpgradeDiff {
        let prev = self.rules();
        let next = candidate.rules();

        let mut added_paths = BTreeSet::new();
        for p in next.granted_paths.difference(&prev.granted_paths) {
            added_paths.insert(FsScopeRule::read(p.clone()));
        }
        for p in next.granted_write_paths.difference(&prev.granted_write_paths) {
            added_paths.insert(FsScopeRule::write(p.clone()));
        }

        PermissionUpgradeDiff {
            added_permissions: next
                .granted_permissions
                .difference(&prev.granted_permissions)
                .cloned()
                .collect(),
            added_hosts: next
                .granted_hosts
                .difference(&prev.granted_hosts)
                .cloned()
                .collect(),
            added_env: next
                .granted_env
                .difference(&prev.granted_env)
                .cloned()
                .collect(),
            added_paths,
            escalated_private_ips: !prev.allow_private_net && next.allow_private_net,
            escalated_private_listen: !prev.allow_private_listen && next.allow_private_listen,
        }
    }

    /// Returns the canonical plugin ID.
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    /// Returns the scoped container directories owned by this plugin.
    pub fn container_dirs(&self) -> &ContainerDirs {
        &self.container_dirs
    }

    /// Returns the immutable [`SharedPermissionRules`] profile.
    pub fn rules(&self) -> &SharedPermissionRules {
        &self.slot.rules
    }

    /// Returns `true` if `self` and `other` share the exact same deduplicated
    /// [`InternedRulesSlot`] allocation.
    pub fn shares_rules_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.slot, &other.slot)
    }

    /// Active preset used during compilation.
    pub fn preset(&self) -> PermissionPreset {
        self.rules().preset()
    }

    /// Granted permission IDs (built-in and custom).
    pub fn granted_permissions(&self) -> &BTreeSet<String> {
        self.rules().granted_permissions()
    }

    /// Explicitly denied permission IDs.
    pub fn denied_permissions(&self) -> &BTreeSet<String> {
        self.rules().denied_permissions()
    }

    /// Granted exact outbound network hosts.
    pub fn granted_hosts(&self) -> &BTreeSet<String> {
        self.rules().granted_hosts()
    }

    /// Explicitly denied outbound network hosts.
    pub fn denied_hosts(&self) -> &BTreeSet<String> {
        self.rules().denied_hosts()
    }

    /// Granted environment variable names.
    pub fn granted_env(&self) -> &BTreeSet<String> {
        self.rules().granted_env()
    }

    /// Granted read-accessible host filesystem roots beyond `container_dirs`.
    pub fn granted_paths(&self) -> &BTreeSet<PathBuf> {
        self.rules().granted_paths()
    }

    /// Granted write-accessible host filesystem roots beyond `container_dirs`.
    pub fn granted_write_paths(&self) -> &BTreeSet<PathBuf> {
        self.rules().granted_write_paths()
    }

    /// Whether private/loopback/link-local IPs are allowed for outbound `net:connect`.
    pub fn allow_private_net(&self) -> bool {
        self.rules().allow_private_net()
    }

    /// Whether private/loopback/link-local IPs are allowed for inbound `net:listen`.
    pub fn allow_private_listen(&self) -> bool {
        self.rules().allow_private_listen()
    }
}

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
        PermissionPreset::Restricted => {
            // Container dirs only; zero network, zero host FS, zero env.
        }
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
                            let norm = normalize_lexical_path(Path::new(target));
                            if !norm.as_os_str().is_empty() {
                                granted_paths.insert(norm);
                            }
                        }
                    }
                    PermissionRequirement::FsWrite { targets, .. } => {
                        granted_permissions.insert("fs:read".to_owned());
                        granted_permissions.insert("fs:write".to_owned());
                        for target in targets {
                            let norm = normalize_lexical_path(Path::new(target));
                            if !norm.as_os_str().is_empty() {
                                granted_paths.insert(norm.clone());
                                granted_write_paths.insert(norm);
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
                        // Concrete listen targets (`net:listen:<target>`) require
                        // explicit lockfile or `policy.allow` approval.
                        granted_permissions.insert("net:listen".to_owned());
                    }
                    PermissionRequirement::EnvRead { targets, .. } => {
                        granted_permissions.insert("env:read".to_owned());
                        for target in targets {
                            granted_env.insert(target.clone());
                        }
                    }
                    PermissionRequirement::SysExec { .. } => {
                        // Concrete executable targets (`sys:exec:<target>`) and
                        // unscoped `sys:exec` require explicit lockfile or
                        // `policy.allow` approval.
                    }
                    PermissionRequirement::Custom { targets, .. } => {
                        for target in targets {
                            granted_permissions.insert(normalize_permission_id(target));
                        }
                    }
                }
            }
        }
    }

    // 2. Lockfile approved entitlements (overrides preset).
    if let Some(lock) = lock_entry {
        if !lock.plugin_id.is_empty() && lock.plugin_id != plugin_id {
            return Err(PermissionError::InvalidManifest {
                plugin_id: plugin_id.clone(),
                reason: format!(
                    "lockfile entry plugin_id '{}' does not match target plugin '{}'",
                    lock.plugin_id, plugin_id
                ),
            });
        }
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
            let norm = normalize_lexical_path(&rule.path);
            if norm.as_os_str().is_empty() {
                continue;
            }
            match rule.mode {
                FsAccessMode::Read => {
                    granted_permissions.insert("fs:read".to_owned());
                    granted_paths.insert(norm);
                }
                FsAccessMode::Write => {
                    granted_permissions.insert("fs:read".to_owned());
                    granted_permissions.insert("fs:write".to_owned());
                    granted_paths.insert(norm.clone());
                    granted_write_paths.insert(norm);
                }
            }
        }
        if lock.allow_private_ips {
            allow_private_net = true;
        }
        if lock.allow_private_listen {
            allow_private_listen = true;
        }
    }

    // 3. Explicit operator `allow` overrides (overrides lock & preset).
    granted_permissions.extend(policy.allow.iter().map(|p| normalize_permission_id(p)));
    if !policy.allow_hosts.is_empty() {
        granted_permissions.insert("net:connect".to_owned());
    }
    granted_hosts.extend(policy.allow_hosts.iter().map(|h| normalize_host(h)));
    granted_env.extend(policy.allow_env.iter().cloned());
    for rule in &policy.allow_paths {
        let norm = normalize_lexical_path(&rule.path);
        if norm.as_os_str().is_empty() {
            continue;
        }
        match rule.mode {
            FsAccessMode::Read => {
                granted_permissions.insert("fs:read".to_owned());
                granted_paths.insert(norm);
            }
            FsAccessMode::Write => {
                granted_permissions.insert("fs:read".to_owned());
                granted_permissions.insert("fs:write".to_owned());
                granted_paths.insert(norm.clone());
                granted_write_paths.insert(norm);
            }
        }
    }

    // 4. Explicit operator `deny` (HIGHEST precedence — strips any grant).
    let denied_permissions: BTreeSet<String> = policy
        .deny
        .iter()
        .map(|p| normalize_permission_id(p))
        .collect();
    let denied_hosts: BTreeSet<String> =
        policy.deny_hosts.iter().map(|h| normalize_host(h)).collect();
    for denied in &denied_permissions {
        granted_permissions.remove(denied);
        if denied == "sys:exec" {
            granted_permissions.retain(|p| !p.starts_with("sys:exec:"));
        }
        if denied == "net:listen" {
            granted_permissions.retain(|p| !p.starts_with("net:listen:"));
        } else if let Some(denied_target) = denied.strip_prefix("net:listen:") {
            granted_permissions.retain(|p| {
                p.strip_prefix("net:listen:")
                    .is_none_or(|granted_target| !host_rule_matches(denied_target, granted_target))
            });
        }
    }
    if denied_permissions.contains("env:read") {
        granted_env.clear();
    }
    if denied_permissions.contains("fs:read") {
        granted_paths.clear();
    }
    if denied_permissions.contains("fs:write") {
        granted_write_paths.clear();
    }
    if denied_permissions.contains("net:https") || denied_permissions.contains("net:connect") {
        granted_hosts.clear();
    } else {
        granted_hosts.retain(|h| !denied_hosts.iter().any(|d| host_rule_matches(d, h)));
    }
    if denied_permissions.contains("net:private") {
        allow_private_net = false;
        allow_private_listen = false;
    }
    if denied_permissions.contains("net:listen") {
        allow_private_listen = false;
    }

    let rules = SharedPermissionRules::build(
        policy.preset,
        granted_permissions,
        denied_permissions,
        granted_hosts,
        denied_hosts,
        granted_env,
        granted_paths,
        granted_write_paths,
        allow_private_net,
        allow_private_listen,
    );

    Ok((plugin_id, rules))
}

/// Zero-allocation fast-path canonicalizer for built-in and custom permission IDs.
///
/// Returns `Cow::Borrowed` whenever `perm_id` (after trimming) is already canonical
/// or maps directly to a static built-in ID, avoiding heap allocation on hot checks.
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
/// (`fs.write`, `net.connect`, `env.read`, `sys.exec:<target>`, `sys.native-load`)
/// and colon-separated policy IDs always match identically.
pub fn normalize_permission_id(perm_id: &str) -> String {
    normalize_permission_id_cow(perm_id).into_owned()
}

/// Canonicalizes an [`IpAddr`] by unwrapping IPv4-mapped IPv6 addresses
/// (`::ffff:a.b.c.d`) to their canonical [`IpAddr::V4`] representation.
pub fn canonicalize_ip_addr(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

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

fn canonicalize_host_str(raw_host: &str) -> Option<String> {
    if raw_host.is_empty() {
        return None;
    }
    if raw_host.contains('%') {
        let v6 = parse_ipv6_with_optional_zone(raw_host)?;
        return Some(canonicalize_ip_addr(IpAddr::V6(v6)).to_string());
    }
    if let Ok(ip) = raw_host.parse::<IpAddr>() {
        return Some(canonicalize_ip_addr(ip).to_string());
    }
    match url::Host::parse(raw_host).ok()? {
        url::Host::Ipv4(v4) => Some(v4.to_string()),
        url::Host::Ipv6(v6) => Some(canonicalize_ip_addr(IpAddr::V6(v6)).to_string()),
        url::Host::Domain(domain) => {
            let trimmed = domain.trim_end_matches('.');
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
    }
}

/// Parses a host or `host:port` / `[ipv6]:port` / bare IPv6 rule into
/// `(normalized_host_without_brackets, Option<port>)` using WHATWG `url::Host`
/// parsing and IPv4-mapped IPv6 canonicalization.
pub fn parse_host_rule(raw: &str) -> Option<(String, Option<u16>)> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        let v6 = parse_ipv6_with_optional_zone(host)?;
        let canon = canonicalize_ip_addr(IpAddr::V6(v6)).to_string();
        let after = &rest[end + 1..];
        if after.is_empty() {
            return Some((canon, None));
        }
        let port_str = after.strip_prefix(':')?;
        if port_str.is_empty() || !port_str.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let port = port_str.parse::<u16>().ok().filter(|&p| p > 0)?;
        return Some((canon, Some(port)));
    }
    if let Some(v6) = parse_ipv6_with_optional_zone(&trimmed) {
        return Some((canonicalize_ip_addr(IpAddr::V6(v6)).to_string(), None));
    }
    if let Some((host, port_str)) = trimmed.rsplit_once(':')
        && !host.contains(':')
        && !port_str.is_empty()
        && port_str.chars().all(|c| c.is_ascii_digit())
    {
        let port = port_str.parse::<u16>().ok().filter(|&p| p > 0)?;
        let normalized = canonicalize_host_str(host)?;
        return Some((normalized, Some(port)));
    }
    if trimmed.contains(':') {
        return None;
    }
    let normalized = canonicalize_host_str(&trimmed)?;
    Some((normalized, None))
}

/// Returns `true` if `rule` matches `candidate`. A portless rule (e.g.
/// `api.example.com`) matches both `api.example.com` and `api.example.com:<any>`.
pub fn host_rule_matches(rule: &str, candidate: &str) -> bool {
    let (Some((rule_host, rule_port)), Some((cand_host, cand_port))) =
        (parse_host_rule(rule), parse_host_rule(candidate))
    else {
        return false;
    };
    if rule_host != cand_host {
        return false;
    }
    match rule_port {
        None => true,
        Some(rp) => cand_port == Some(rp),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CompiledHostRule {
    host: Box<str>,
    port: Option<u16>,
    ip: Option<IpAddr>,
}

impl CompiledHostRule {
    fn parse(raw: &str) -> Option<Self> {
        let (host, port) = parse_host_rule(raw)?;
        let ip = host.parse::<IpAddr>().ok().map(canonicalize_ip_addr);
        Some(Self {
            host: host.into_boxed_str(),
            port,
            ip,
        })
    }

    #[inline]
    fn matches_allow(&self, cand_host: &str, cand_port: Option<u16>) -> bool {
        if self.host.as_ref() != cand_host {
            return false;
        }
        match self.port {
            None => true,
            Some(rp) => cand_port == Some(rp),
        }
    }

    #[inline]
    fn matches_deny(&self, cand_host: &str, cand_port: Option<u16>) -> bool {
        if self.host.as_ref() != cand_host {
            return false;
        }
        match (self.port, cand_port) {
            (None, _) | (_, None) => true,
            (Some(rp), Some(cp)) => rp == cp,
        }
    }

    #[inline]
    fn matches_ip_deny(&self, canonical_ip: IpAddr, target_port: Option<u16>) -> bool {
        self.ip == Some(canonical_ip)
            && (self.port.is_none() || target_port.is_none() || self.port == target_port)
    }
}

fn compile_host_rules<'a>(rules: impl IntoIterator<Item = &'a str>) -> Box<[CompiledHostRule]> {
    rules
        .into_iter()
        .filter_map(CompiledHostRule::parse)
        .collect::<Vec<_>>()
        .into_boxed_slice()
}

#[inline]
fn is_private_hostname(bare_host: &str) -> bool {
    bare_host == "localhost"
        || bare_host.ends_with(".localhost")
        || bare_host.ends_with(".local")
        || bare_host.ends_with(".internal")
}

fn format_host_port(bare_host: &str, port: Option<u16>) -> String {
    match port {
        Some(p) if bare_host.contains(':') => format!("[{bare_host}]:{p}"),
        Some(p) => format!("{bare_host}:{p}"),
        None => bare_host.to_owned(),
    }
}

fn normalize_host_fallback(host: &str) -> String {
    host.trim()
        .to_ascii_lowercase()
        .trim_end_matches('.')
        .to_owned()
}

/// Normalizes a hostname or `host:port` specifier for case-insensitive matching.
pub fn normalize_host(host: &str) -> String {
    if let Some((h, port)) = parse_host_rule(host) {
        return format_host_port(&h, port);
    }
    normalize_host_fallback(host)
}

/// Human-readable localized audit line for CLI/UI permission prompts.
#[derive(Clone, Debug, PartialEq, Eq)]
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

#[derive(Clone, Debug)]
struct CompiledHostRules {
    granted_hosts: Box<[CompiledHostRule]>,
    denied_hosts: Box<[CompiledHostRule]>,
    granted_listen: Box<[CompiledHostRule]>,
    denied_listen: Box<[CompiledHostRule]>,
}

impl CompiledHostRules {
    fn compile(
        granted_hosts: &BTreeSet<String>,
        denied_hosts: &BTreeSet<String>,
        granted_permissions: &BTreeSet<String>,
        denied_permissions: &BTreeSet<String>,
    ) -> Self {
        let granted_hosts = compile_host_rules(granted_hosts.iter().map(String::as_str));
        let denied_hosts = compile_host_rules(denied_hosts.iter().map(String::as_str));
        let granted_listen = compile_host_rules(
            granted_permissions
                .iter()
                .filter_map(|p| p.strip_prefix("net:listen:")),
        );
        let denied_listen = compile_host_rules(
            denied_permissions
                .iter()
                .filter_map(|p| p.strip_prefix("net:listen:")),
        );
        Self {
            granted_hosts,
            denied_hosts,
            granted_listen,
            denied_listen,
        }
    }
}

/// Target descriptor for a single-entry outbound [`PermissionChecker::check_net_connect`] check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetConnectTarget<'a> {
    /// Hostname, IP literal, or `host:port` / `[ipv6]:port` specifier.
    pub host: &'a str,
    /// Optional explicit port (must not be `0` or conflict with a port in `host`).
    pub port: Option<u16>,
    /// Optional resolved IP address for DNS-rebinding / SSRF enforcement.
    pub resolved_ip: Option<IpAddr>,
    /// Optional scheme indicator:
    /// - `Some(true)`: HTTPS (default port 443 when portless).
    /// - `Some(false)`: plaintext HTTP (default port 80 when portless; enforces `net:http` deny).
    /// - `None`: scheme-agnostic TCP connect.
    pub is_https: Option<bool>,
}

impl<'a> NetConnectTarget<'a> {
    /// Creates a scheme-agnostic outbound target for `host`.
    pub const fn new(host: &'a str) -> Self {
        Self {
            host,
            port: None,
            resolved_ip: None,
            is_https: None,
        }
    }

    /// Sets an explicit target port.
    pub const fn with_port(mut self, port: u16) -> Self {
        self.port = Some(port);
        self
    }

    /// Attaches a resolved IP address for SSRF / IP-deny checking.
    pub const fn with_resolved_ip(mut self, ip: IpAddr) -> Self {
        self.resolved_ip = Some(ip);
        self
    }

    /// Attaches an explicit HTTP (`false`) vs HTTPS (`true`) scheme flag.
    pub const fn with_https(mut self, is_https: bool) -> Self {
        self.is_https = Some(is_https);
        self
    }
}

/// Target descriptor for a single-entry inbound [`PermissionChecker::check_net_listen`] check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetListenTarget<'a> {
    /// Bind hostname, IP literal, or `host:port` / `[ipv6]:port` specifier.
    pub host: &'a str,
    /// Optional explicit bind port (must not be `0` or conflict with a port in `host`).
    pub port: Option<u16>,
    /// Optional resolved IP address for hostname bind targets.
    pub resolved_ip: Option<IpAddr>,
}

impl<'a> NetListenTarget<'a> {
    /// Creates a listen target for `host`.
    pub const fn new(host: &'a str) -> Self {
        Self {
            host,
            port: None,
            resolved_ip: None,
        }
    }

    /// Sets an explicit bind port.
    pub const fn with_port(mut self, port: u16) -> Self {
        self.port = Some(port);
        self
    }

    /// Attaches a resolved IP address for private-listen / IP-deny checking.
    pub const fn with_resolved_ip(mut self, ip: IpAddr) -> Self {
        self.resolved_ip = Some(ip);
        self
    }
}

/// Non-optional, O(1)-clonable runtime authority token shared across Native,
/// Wasm, and JS executors.
///
/// Wrapping `Arc<PermissionChecker>` guarantees zero extra allocations when
/// cloned into hostcalls or across plugin executors while enforcing fail-closed
/// permission checks by construction.
#[derive(Clone, Debug)]
pub struct PluginAuthority(Arc<PermissionChecker>);

impl PluginAuthority {
    /// Wraps an existing `Arc<PermissionChecker>` as a [`PluginAuthority`].
    pub fn new(checker: Arc<PermissionChecker>) -> Self {
        Self(checker)
    }

    /// Constructs a [`PluginAuthority`] directly from a compiled [`PermissionGrant`].
    pub fn from_grant(grant: PermissionGrant) -> Self {
        Self(Arc::new(PermissionChecker::new(grant)))
    }

    /// Constructs a maximally restrictive, deny-all [`PluginAuthority`] that
    /// permits only the plugin's own `container_dirs` and denies every network,
    /// host filesystem, environment, subprocess, and custom permission.
    pub fn restricted_deny_all(
        plugin_id: impl Into<String>,
        container_dirs: ContainerDirs,
    ) -> Self {
        Self::from_grant(PermissionGrant::restricted_deny_all(
            plugin_id,
            container_dirs,
        ))
    }

    /// Returns the canonical plugin ID governed by this authority.
    pub fn plugin_id(&self) -> &str {
        self.0.plugin_id()
    }

    /// Returns the scoped container directories owned by this plugin.
    pub fn container_dirs(&self) -> &ContainerDirs {
        self.0.container_dirs()
    }

    /// Returns a copy of this authority sharing the same interned permission rules
    /// but bound to `container_dirs`.
    pub fn with_container_dirs(&self, container_dirs: ContainerDirs) -> Self {
        let grant = PermissionGrant {
            plugin_id: self.0.grant.plugin_id.clone(),
            container_dirs,
            slot: Arc::clone(&self.0.grant.slot),
        };
        Self::from_grant(grant)
    }

    /// Returns a reference to the underlying [`PermissionChecker`].
    pub fn checker(&self) -> &PermissionChecker {
        &self.0
    }

    /// Returns a reference to the underlying `Arc<PermissionChecker>`.
    pub fn checker_arc(&self) -> &Arc<PermissionChecker> {
        &self.0
    }
}

impl CallerPermissionCheck for PluginAuthority {
    fn has_permission(&self, caller_plugin_id: &str, permission_id: &str) -> bool {
        self.0.has_permission(caller_plugin_id, permission_id)
    }
}

/// Unified fail-closed runtime permission checker shared by Native, Wasmtime/WASI,
/// and JS executors.
#[derive(Clone, Debug)]
pub struct PermissionChecker {
    grant: PermissionGrant,
}

impl PermissionChecker {
    /// Constructs a checker backed by an immutable [`PermissionGrant`].
    pub fn new(grant: PermissionGrant) -> Self {
        Self { grant }
    }

    /// Constructs a checker directly from per-plugin identity and an interned
    /// [`InternedRulesSlot`].
    pub fn from_slot(
        plugin_id: impl Into<String>,
        container_dirs: ContainerDirs,
        slot: Arc<InternedRulesSlot>,
    ) -> Self {
        Self::new(PermissionGrant::from_slot(plugin_id, container_dirs, slot))
    }

    /// Returns the underlying immutable [`PermissionGrant`].
    pub fn grant(&self) -> &PermissionGrant {
        &self.grant
    }

    /// Returns the canonical plugin ID governed by this checker.
    pub fn plugin_id(&self) -> &str {
        self.grant.plugin_id()
    }

    /// Returns the scoped container directories owned by this plugin.
    pub fn container_dirs(&self) -> &ContainerDirs {
        self.grant.container_dirs()
    }

    /// Returns the immutable [`SharedPermissionRules`] profile.
    pub fn rules(&self) -> &SharedPermissionRules {
        self.grant.rules()
    }

    /// Checks whether a built-in or custom permission ID is granted.
    pub fn check_permission(&self, perm_id: &str) -> Result<(), PermissionError> {
        let canonical = normalize_permission_id_cow(perm_id);
        let canon = canonical.as_ref();
        if let Some(target) = canon.strip_prefix("net:listen:") {
            return self.check_net_listen(NetListenTarget::new(target));
        }
        let rules = self.rules();
        if rules.denied_permissions.contains(canon)
            || (canon.starts_with("sys:exec:") && rules.denied_permissions.contains("sys:exec"))
        {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: canonical.into_owned(),
                resource: perm_id.to_owned(),
                reason: "explicitly denied by policy".to_owned(),
            });
        }
        if rules.granted_permissions.contains(canon)
            || (canon.starts_with("sys:exec:") && rules.granted_permissions.contains("sys:exec"))
        {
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

    /// Single-entry inbound `net:listen` check enforcing explicit deny rules
    /// (including portless host denies and resolved IP denies),
    /// `allow_private_listen`, and granted `net:listen:<target>` entries.
    pub fn check_net_listen(&self, target: NetListenTarget<'_>) -> Result<(), PermissionError> {
        let rules = self.rules();
        let Some((bare_host, host_port)) = parse_host_rule(target.host) else {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:listen".to_owned(),
                resource: target.host.to_owned(),
                reason: "invalid listen host".to_owned(),
            });
        };
        if target.port == Some(0) {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:listen".to_owned(),
                resource: target.host.to_owned(),
                reason: "port 0 is forbidden in listen check".to_owned(),
            });
        }
        if let (Some(hp), Some(p)) = (host_port, target.port)
            && hp != p
        {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:listen".to_owned(),
                resource: format!("{} (port {p})", target.host),
                reason: "conflicting ports in listen target".to_owned(),
            });
        }
        let effective_port = target.port.or(host_port);
        let format_resource = || format_host_port(&bare_host, effective_port);

        if rules.denied_permissions.contains("net:listen") {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:listen".to_owned(),
                resource: format_resource(),
                reason: "listen access explicitly denied by policy".to_owned(),
            });
        }

        if rules
            .compiled
            .denied_listen
            .iter()
            .any(|rule| rule.matches_deny(&bare_host, effective_port))
        {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:listen".to_owned(),
                resource: format_resource(),
                reason: "listen target explicitly denied by policy".to_owned(),
            });
        }

        if let Some(ip) = target.resolved_ip {
            let canonical_ip = canonicalize_ip_addr(ip);
            if rules
                .compiled
                .denied_listen
                .iter()
                .any(|rule| rule.matches_ip_deny(canonical_ip, effective_port))
            {
                return Err(PermissionError::Denied {
                    plugin_id: self.grant.plugin_id.clone(),
                    permission: "net:listen".to_owned(),
                    resource: format!("{} ({canonical_ip})", format_resource()),
                    reason: "resolved listen IP explicitly denied by policy".to_owned(),
                });
            }
        }

        let is_private_host = is_private_hostname(&bare_host)
            || bare_host
                .parse::<IpAddr>()
                .is_ok_and(is_private_or_metadata_ip)
            || target.resolved_ip.is_some_and(is_private_or_metadata_ip);
        if is_private_host && !rules.allow_private_listen {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:private".to_owned(),
                resource: format_resource(),
                reason: "private/loopback listen binding requires allow_private_listen".to_owned(),
            });
        }

        if rules
            .compiled
            .granted_listen
            .iter()
            .any(|rule| rule.matches_allow(&bare_host, effective_port))
        {
            Ok(())
        } else {
            Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:listen".to_owned(),
                resource: format_resource(),
                reason: "listen target is not in plugin allowlist".to_owned(),
            })
        }
    }

    /// Single-entry outbound network check enforcing scheme-level `net:http`
    /// denies, SSRF private/metadata IP blocking (including IPv4-mapped IPv6),
    /// explicit host/IP deny rules, and host allowlists.
    pub fn check_net_connect(&self, target: NetConnectTarget<'_>) -> Result<(), PermissionError> {
        let rules = self.rules();
        let parsed = parse_host_rule(target.host);

        if target.port == Some(0) {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:https".to_owned(),
                resource: target.host.to_owned(),
                reason: "port 0 is forbidden in connect check".to_owned(),
            });
        }

        if target.is_https == Some(false) && rules.denied_permissions.contains("net:http") {
            let resource = match &parsed {
                Some((h, port)) => format_host_port(h, target.port.or(*port)),
                None => normalize_host_fallback(target.host),
            };
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:http".to_owned(),
                resource,
                reason: "plaintext HTTP access explicitly denied by policy".to_owned(),
            });
        }

        let Some((bare_host, host_port)) = parsed else {
            let normalized_host = normalize_host_fallback(target.host);
            if normalized_host.is_empty() {
                return Err(PermissionError::Denied {
                    plugin_id: self.grant.plugin_id.clone(),
                    permission: "net:https".to_owned(),
                    resource: normalized_host,
                    reason: "empty host is forbidden".to_owned(),
                });
            }
            if rules.denied_permissions.contains("net:https")
                || rules.denied_permissions.contains("net:connect")
            {
                return Err(PermissionError::Denied {
                    plugin_id: self.grant.plugin_id.clone(),
                    permission: "net:https".to_owned(),
                    resource: normalized_host,
                    reason: "network access explicitly denied by policy".to_owned(),
                });
            }
            if let Some(ip) = target.resolved_ip
                && !rules.allow_private_net
                && is_private_or_metadata_ip(ip)
            {
                return Err(PermissionError::Denied {
                    plugin_id: self.grant.plugin_id.clone(),
                    permission: "net:private".to_owned(),
                    resource: format!("{normalized_host} ({ip})"),
                    reason: "SSRF protection blocked private, loopback, or metadata IP".to_owned(),
                });
            }
            if let Some(ip) = target.resolved_ip {
                let canonical_ip = canonicalize_ip_addr(ip);
                if rules
                    .compiled
                    .denied_hosts
                    .iter()
                    .any(|rule| rule.matches_ip_deny(canonical_ip, target.port))
                {
                    return Err(PermissionError::Denied {
                        plugin_id: self.grant.plugin_id.clone(),
                        permission: "net:https".to_owned(),
                        resource: format!("{normalized_host} ({canonical_ip})"),
                        reason: "resolved IP explicitly denied by policy".to_owned(),
                    });
                }
            }
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:https".to_owned(),
                resource: normalized_host,
                reason: "host is not in plugin allowlist".to_owned(),
            });
        };

        if let (Some(hp), Some(p)) = (host_port, target.port)
            && hp != p
        {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:https".to_owned(),
                resource: format!("{} (port {p})", target.host),
                reason: "conflicting ports in connect target".to_owned(),
            });
        }

        let target_port = target.port.or(host_port).or_else(|| {
            target
                .is_https
                .map(|https| if https { 443 } else { 80 })
        });
        let format_resource = || format_host_port(&bare_host, target_port);

        if rules.denied_permissions.contains("net:https")
            || rules.denied_permissions.contains("net:connect")
        {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:https".to_owned(),
                resource: format_resource(),
                reason: "network access explicitly denied by policy".to_owned(),
            });
        }

        if let Some(ip) = target.resolved_ip
            && !rules.allow_private_net
            && is_private_or_metadata_ip(ip)
        {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:private".to_owned(),
                resource: format!("{} ({ip})", format_resource()),
                reason: "SSRF protection blocked private, loopback, or metadata IP".to_owned(),
            });
        }

        if !rules.allow_private_net && is_private_hostname(&bare_host) {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:private".to_owned(),
                resource: format_resource(),
                reason: "SSRF protection blocked private/local hostname".to_owned(),
            });
        }

        if !rules.allow_private_net
            && let Ok(literal_ip) = bare_host.parse::<IpAddr>()
            && is_private_or_metadata_ip(literal_ip)
        {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:private".to_owned(),
                resource: format_resource(),
                reason: "SSRF protection blocked private, loopback, or metadata IP literal"
                    .to_owned(),
            });
        }

        if rules
            .compiled
            .denied_hosts
            .iter()
            .any(|rule| rule.matches_deny(&bare_host, target_port))
        {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:https".to_owned(),
                resource: format_resource(),
                reason: "host explicitly denied by policy".to_owned(),
            });
        }

        if let Some(ip) = target.resolved_ip {
            let canonical_ip = canonicalize_ip_addr(ip);
            if rules
                .compiled
                .denied_hosts
                .iter()
                .any(|rule| rule.matches_ip_deny(canonical_ip, target_port))
            {
                return Err(PermissionError::Denied {
                    plugin_id: self.grant.plugin_id.clone(),
                    permission: "net:https".to_owned(),
                    resource: format!("{} ({canonical_ip})", format_resource()),
                    reason: "resolved IP explicitly denied by policy".to_owned(),
                });
            }
        }

        if rules
            .compiled
            .granted_hosts
            .iter()
            .any(|rule| rule.matches_allow(&bare_host, target_port))
        {
            Ok(())
        } else {
            Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:https".to_owned(),
                resource: format_resource(),
                reason: "host is not in plugin allowlist".to_owned(),
            })
        }
    }

    /// Checks filesystem access against the plugin's scoped container
    /// directories (`data_dir`, `cache_dir`, `tmp_dir`) and explicitly allowed
    /// host roots, preventing `..` traversal and symlink (including dangling
    /// symlink) escapes.
    pub fn check_fs_path(
        &self,
        path: &Path,
        mode: FsAccessMode,
    ) -> Result<PathBuf, PermissionError> {
        let rules = self.rules();
        let perm = mode.permission_id();
        if rules.denied_permissions.contains(perm) {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: perm.to_owned(),
                resource: path.display().to_string(),
                reason: "filesystem access explicitly denied by policy".to_owned(),
            });
        }

        let resolved = resolve_with_symlink_check(path).map_err(|reason| {
            PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: perm.to_owned(),
                resource: path.display().to_string(),
                reason: reason.to_owned(),
            }
        })?;

        let container_roots = [
            self.grant.container_dirs.get(ContainerDirKind::Data),
            self.grant.container_dirs.get(ContainerDirKind::Cache),
            self.grant.container_dirs.get(ContainerDirKind::Tmp),
        ];

        for root in container_roots {
            if let Ok(norm_root) = resolve_with_symlink_check(root)
                && confined_path_starts_with(&resolved, &norm_root)
            {
                return Ok(resolved);
            }
        }

        let allowed_roots = match mode {
            FsAccessMode::Write => &rules.granted_write_paths,
            FsAccessMode::Read => &rules.granted_paths,
        };
        for allowed_root in allowed_roots {
            if let Ok(norm_root) = resolve_with_symlink_check(allowed_root)
                && confined_path_starts_with(&resolved, &norm_root)
            {
                if mode.is_write() && !rules.granted_permissions.contains("fs:write") {
                    return Err(PermissionError::Denied {
                        plugin_id: self.grant.plugin_id.clone(),
                        permission: "fs:write".to_owned(),
                        resource: path.display().to_string(),
                        reason: "write access outside container dirs requires `fs:write` permission"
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
                return Ok(resolved);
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
        if rules.denied_permissions.contains("env:read") {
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
    /// without re-running URL percent-decoding (prevents double-decoding of
    /// literal `%` filenames).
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

        let path_str = path.to_string_lossy();
        #[cfg(not(windows))]
        let has_forbidden_sep = path_str.contains('\\');
        #[cfg(windows)]
        let has_forbidden_sep = false;
        if path.as_os_str().is_empty()
            || path_str.contains('\0')
            || has_forbidden_sep
            || path_str.chars().any(|c| c.is_control())
        {
            return Err(deny("JS module path is empty or contains forbidden characters"));
        }
        let root = resolve_with_symlink_check(plugin_root).map_err(deny)?;
        let target = resolve_with_symlink_check(path).map_err(deny)?;
        if confined_path_starts_with(&target, &root) {
            Ok(())
        } else {
            Err(deny("JS module import escapes plugin package root"))
        }
    }

    /// Checks a JS `ModuleLoader` specifier (`file://...`, relative path, etc.)
    /// so JS plugins cannot import arbitrary host files, remote URLs,
    /// percent-encoded traversals, or symlinks outside `plugin_root`.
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
            || specifier.contains('\0')
            || specifier.contains('\\')
            || specifier.chars().any(|c| c.is_control())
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
                let path_str = file_path.to_string_lossy();
                #[cfg(not(windows))]
                let has_forbidden_sep = path_str.contains('\\');
                #[cfg(windows)]
                let has_forbidden_sep = false;
                if path_str.contains('\0')
                    || has_forbidden_sep
                    || path_str.chars().any(|c| c.is_control())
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
        if decoded.contains('\0')
            || decoded.contains('\\')
            || decoded.chars().any(|c| c.is_control())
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

        if raw_path_part.starts_with("./")
            || raw_path_part.starts_with("../")
            || raw_path_part == ".."
            || decoded.starts_with("./")
            || decoded.starts_with("../")
            || decoded == ".."
        {
            let candidate = root.join(&decoded);
            let target = resolve_with_symlink_check(&candidate).map_err(deny)?;
            if confined_path_starts_with(&target, &root) {
                return Ok(());
            }
            return Err(deny("relative JS module import escapes plugin package root"));
        }

        if decoded.contains("..") {
            return Err(deny("JS module specifier contains forbidden traversal"));
        }
        let bare_candidate = root.join(&decoded);
        let target = resolve_with_symlink_check(&bare_candidate).map_err(deny)?;
        if !confined_path_starts_with(&target, &root) {
            return Err(deny(
                "JS module import escapes plugin package root via symlink",
            ));
        }
        Ok(())
    }

    fn resolve_audit_fs_target(&self, target: &str) -> PathBuf {
        let trimmed = target.trim();
        let trimmed = trimmed.strip_prefix("./").unwrap_or(trimmed);
        if trimmed == "data" {
            return self
                .grant
                .container_dirs
                .get(ContainerDirKind::Data)
                .to_path_buf();
        }
        if let Some(rest) = trimmed.strip_prefix("data/") {
            let rest = rest.trim_start_matches('/');
            return self
                .grant
                .container_dirs
                .get(ContainerDirKind::Data)
                .join(rest);
        }
        if trimmed == "cache" {
            return self
                .grant
                .container_dirs
                .get(ContainerDirKind::Cache)
                .to_path_buf();
        }
        if let Some(rest) = trimmed.strip_prefix("cache/") {
            let rest = rest.trim_start_matches('/');
            return self
                .grant
                .container_dirs
                .get(ContainerDirKind::Cache)
                .join(rest);
        }
        if trimmed == "tmp" {
            return self
                .grant
                .container_dirs
                .get(ContainerDirKind::Tmp)
                .to_path_buf();
        }
        if let Some(rest) = trimmed.strip_prefix("tmp/") {
            let rest = rest.trim_start_matches('/');
            return self
                .grant
                .container_dirs
                .get(ContainerDirKind::Tmp)
                .join(rest);
        }
        PathBuf::from(trimmed)
    }

    /// Renders a localized, ANSI-sanitized audit report for all permissions
    /// declared in `entitlements` (both `required` and `optional`).
    pub fn audit_entitlements(
        &self,
        entitlements: &PermissionEntitlements,
        locale: &str,
    ) -> Vec<PermissionAuditItem> {
        let mut items = Vec::new();
        for req in entitlements.required.iter().chain(entitlements.optional.iter()) {
            let desc = req.reason().resolve(locale);
            match req {
                PermissionRequirement::Custom { targets, .. } => {
                    for target in targets {
                        items.push(PermissionAuditItem {
                            id: target.clone(),
                            level: PermissionLevel::Dangerous,
                            description: desc.clone(),
                            granted: self.check_permission(target).is_ok(),
                        });
                    }
                }
                PermissionRequirement::FsRead { targets, .. } => {
                    let granted = if targets.is_empty() {
                        self.check_permission("fs:read").is_ok()
                    } else {
                        targets.iter().all(|target| {
                            let resolved = self.resolve_audit_fs_target(target);
                            self.check_fs_path(&resolved, FsAccessMode::Read).is_ok()
                        })
                    };
                    items.push(PermissionAuditItem {
                        id: req.domain().to_owned(),
                        level: PermissionLevel::Normal,
                        description: desc,
                        granted,
                    });
                }
                PermissionRequirement::FsWrite { targets, .. } => {
                    let granted = if targets.is_empty() {
                        self.check_permission("fs:write").is_ok()
                    } else {
                        targets.iter().all(|target| {
                            let resolved = self.resolve_audit_fs_target(target);
                            self.check_fs_path(&resolved, FsAccessMode::Write).is_ok()
                        })
                    };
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
                        && if targets.is_empty() {
                            self.check_permission("net:connect").is_ok()
                        } else {
                            targets
                                .iter()
                                .all(|target| {
                                    self.check_net_connect(NetConnectTarget::new(target)).is_ok()
                                })
                        };
                    items.push(PermissionAuditItem {
                        id: req.domain().to_owned(),
                        level: PermissionLevel::Dangerous,
                        description: desc,
                        granted,
                    });
                }
                PermissionRequirement::NetListen { targets, .. } => {
                    let granted = if targets.is_empty() {
                        self.check_permission("net:listen").is_ok()
                    } else {
                        targets
                            .iter()
                            .all(|target| {
                                self.check_net_listen(NetListenTarget::new(target)).is_ok()
                            })
                    };
                    items.push(PermissionAuditItem {
                        id: req.domain().to_owned(),
                        level: PermissionLevel::Dangerous,
                        description: desc,
                        granted,
                    });
                }
                PermissionRequirement::EnvRead { targets, .. } => {
                    let granted = if targets.is_empty() {
                        self.check_permission("env:read").is_ok()
                    } else {
                        targets
                            .iter()
                            .all(|target| self.check_env_var(target).is_ok())
                    };
                    items.push(PermissionAuditItem {
                        id: req.domain().to_owned(),
                        level: PermissionLevel::Dangerous,
                        description: desc,
                        granted,
                    });
                }
                PermissionRequirement::SysExec { targets, .. } => {
                    let granted = if targets.is_empty() {
                        self.check_permission("sys:exec").is_ok()
                    } else {
                        targets.iter().all(|target| {
                            let specific = format!("sys:exec:{}", target.trim());
                            self.check_permission(&specific).is_ok()
                        })
                    };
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

impl CallerPermissionCheck for PermissionChecker {
    fn has_permission(&self, caller_plugin_id: &str, permission_id: &str) -> bool {
        if caller_plugin_id != self.grant.plugin_id {
            return false;
        }
        self.check_permission(permission_id).is_ok()
    }
}

/// Returns `true` for loopback, RFC1918 private, CGNAT, link-local / cloud
/// metadata (`169.254.0.0/16`), unspecified/reserved (`0.0.0.0/8`, `192.0.0/24`,
/// `198.18/15`, `240/4`), IPv6 ULA/link-local/site-local, IPv4-mapped/compatible,
/// NAT64, 6to4, and Teredo addresses.
pub fn is_private_or_metadata_ip(ip: IpAddr) -> bool {
    match canonicalize_ip_addr(ip) {
        IpAddr::V4(v4) => is_private_v4(v4),
        IpAddr::V6(v6) => is_private_v6(v6),
    }
}

fn is_private_v4(ip: Ipv4Addr) -> bool {
    use ipnet::Ipv4Net;
    use std::sync::LazyLock;

    static BLOCKED_V4: LazyLock<Vec<Ipv4Net>> = LazyLock::new(|| {
        [
            "0.0.0.0/8",
            "10.0.0.0/8",
            "100.64.0.0/10",
            "127.0.0.0/8",
            "169.254.0.0/16",
            "172.16.0.0/12",
            "192.0.0.0/24",
            "192.0.2.0/24",
            "192.168.0.0/16",
            "198.18.0.0/15",
            "198.51.100.0/24",
            "203.0.113.0/24",
            "224.0.0.0/4",
            "240.0.0.0/4",
        ]
        .into_iter()
        .map(|cidr| cidr.parse::<Ipv4Net>().expect("valid static IPv4 CIDR"))
        .collect()
    });

    BLOCKED_V4.iter().any(|net| net.contains(&ip))
}

fn is_private_v6(ip: Ipv6Addr) -> bool {
    use ipnet::Ipv6Net;
    use std::sync::LazyLock;

    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_private_v4(v4);
    }

    static BLOCKED_V6: LazyLock<Vec<Ipv6Net>> = LazyLock::new(|| {
        [
            "::/128",
            "::1/128",
            "100::/64",
            "64:ff9b:1::/48",
            "2001::/32",
            "2001:2::/48",
            "2001:10::/28",
            "2001:20::/28",
            "2001:db8::/32",
            "3fff::/20",
            "5f00::/16",
            "fc00::/7",
            "fe80::/10",
            "fec0::/10",
            "ff00::/8",
        ]
        .into_iter()
        .map(|cidr| cidr.parse::<Ipv6Net>().expect("valid static IPv6 CIDR"))
        .collect()
    });

    if BLOCKED_V6.iter().any(|net| net.contains(&ip)) {
        return true;
    }

    let segs = ip.segments();
    // Deprecated IPv4-compatible IPv6 ::a.b.c.d
    if segs[0..6] == [0, 0, 0, 0, 0, 0] && (segs[6] != 0 || segs[7] > 1) {
        let v4 = Ipv4Addr::from(((segs[6] as u32) << 16) | (segs[7] as u32));
        return is_private_v4(v4);
    }
    // NAT64 well-known prefix 64:ff9b::/96
    if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2..6] == [0, 0, 0, 0] {
        let v4 = Ipv4Addr::from(((segs[6] as u32) << 16) | (segs[7] as u32));
        return is_private_v4(v4);
    }
    // 6to4 (2002::/16) — embeds IPv4 in segs[1..3]
    if segs[0] == 0x2002 {
        let v4 = Ipv4Addr::from(((segs[1] as u32) << 16) | (segs[2] as u32));
        return is_private_v4(v4);
    }
    // IPv4-translated (::ffff:0:0:0/96)
    if segs[0..4] == [0, 0, 0, 0] && segs[4] == 0xffff && segs[5] == 0 {
        let v4 = Ipv4Addr::from(((segs[6] as u32) << 16) | (segs[7] as u32));
        return is_private_v4(v4);
    }
    false
}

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

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                None | Some(Component::ParentDir | Component::CurDir) => {
                    stack.push(Component::ParentDir);
                }
            },
            other => stack.push(other),
        }
    }
    let mut out = PathBuf::new();
    for comp in stack {
        out.push(comp.as_os_str());
    }
    out
}

/// Normalizes Windows verbatim disk prefixes (`\\?\C:\...`) to standard
/// uppercase drive prefixes (`C:\...`) so paths from `canonicalize`,
/// `GetFinalPathNameByHandleW`, and `Url::to_file_path` compare consistently.
pub fn normalize_confined_path(path: &Path) -> PathBuf {
    use std::path::Prefix;

    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(pre) => match pre.kind() {
                Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                    out.push(format!("{}:", (drive as char).to_ascii_uppercase()));
                }
                _ => out.push(pre.as_os_str()),
            },
            Component::RootDir => out.push(std::path::MAIN_SEPARATOR_STR),
            Component::CurDir => {}
            Component::ParentDir => out.push(".."),
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

/// Checks whether `path` lies inside `root` after normalizing Windows verbatim
/// disk prefixes (and comparing path components case-insensitively on Windows).
pub fn confined_path_starts_with(path: &Path, root: &Path) -> bool {
    #[cfg(not(windows))]
    {
        path.starts_with(root)
    }
    #[cfg(windows)]
    {
        let norm_path = normalize_confined_path(path);
        let norm_root = normalize_confined_path(root);
        let mut path_comps = norm_path.components();
        for root_comp in norm_root.components() {
            let Some(path_comp) = path_comps.next() else {
                return false;
            };
            let matches = match (path_comp, root_comp) {
                (Component::Prefix(a), Component::Prefix(b)) => a
                    .as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy()),
                (Component::RootDir, Component::RootDir) => true,
                (Component::CurDir, Component::CurDir) => true,
                (Component::ParentDir, Component::ParentDir) => true,
                (Component::Normal(a), Component::Normal(b)) => {
                    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
                }
                _ => false,
            };
            if !matches {
                return false;
            }
        }
        true
    }
}

/// Checks whether two confined paths refer to the same location after
/// normalizing Windows verbatim disk prefixes and Windows case-insensitivity.
pub fn confined_paths_equal(a: &Path, b: &Path) -> bool {
    #[cfg(not(windows))]
    {
        a == b
    }
    #[cfg(windows)]
    {
        confined_path_starts_with(a, b) && confined_path_starts_with(b, a)
    }
}

fn is_symlink_or_reparse_point(meta: &std::fs::Metadata) -> bool {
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

fn resolve_with_symlink_check(path: &Path) -> Result<PathBuf, &'static str> {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::io::ErrorKind;
    use std::path::Prefix;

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

    let push_components =
        |p: &Path, queue: &mut VecDeque<Step>, front: bool| -> Result<(), &'static str> {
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
                            return Err(
                                "sandbox filesystem path must not use UNC or device prefixes",
                            );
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
                    Ok(meta) if is_symlink_or_reparse_point(&meta) => {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs_for(idx: usize) -> ContainerDirs {
        let base = PathBuf::from(format!("/tmp/cordis-perm-test/plugin-{idx}"));
        ContainerDirs {
            data_dir: base.join("data"),
            cache_dir: base.join("cache"),
            tmp_dir: base.join("tmp"),
        }
    }

    #[test]
    fn host_interner_deduplicates_1000_plugins_and_reclaims_deterministically() {
        let interner = PermissionPolicyInterner::new();
        let mut policy = PermissionPolicyConfig {
            preset: PermissionPreset::Standard,
            ..Default::default()
        };
        policy.allow.insert("net:https".to_owned());
        policy
            .allow_hosts
            .insert("api.intern-invariant.example".to_owned());
        policy.allow_env.insert("CORDIS_INTERN_TOKEN".to_owned());

        let entitlements = PermissionEntitlements::default();
        let authorities: Vec<PluginAuthority> = (0..1_000)
            .map(|i| {
                interner
                    .compile_authority(
                        format!("org.invariant.plugin{i}"),
                        &entitlements,
                        None,
                        &policy,
                        dirs_for(i),
                    )
                    .expect("compile authority")
            })
            .collect();

        assert_eq!(interner.live_entry_count(), 1);
        assert_eq!(interner.total_slot_count(), 1);
        assert_eq!(interner.bucket_count(), 1);

        let first = authorities[0].checker().grant();
        for auth in &authorities[1..] {
            assert!(first.shares_rules_with(auth.checker().grant()));
        }

        drop(authorities);
        assert_eq!(interner.live_entry_count(), 0);
        assert_eq!(interner.total_slot_count(), 0);
        assert_eq!(interner.bucket_count(), 0);
    }

    #[test]
    fn concurrent_interner_stress_test_zero_deadlock_on_drop_and_eviction() {
        let interner = PermissionPolicyInterner::new();
        let entitlements = PermissionEntitlements::default();

        std::thread::scope(|scope| {
            for t in 0..8usize {
                let interner = Arc::clone(&interner);
                let entitlements = &entitlements;
                scope.spawn(move || {
                    for iter in 0..250usize {
                        let mut policy = PermissionPolicyConfig {
                            preset: PermissionPreset::Standard,
                            ..Default::default()
                        };
                        // Cycle across 16 distinct profiles to trigger frequent
                        // intern hits, drops, and watermark sweeps concurrently.
                        let profile = (t + iter) % 16;
                        policy
                            .allow_hosts
                            .insert(format!("svc-{profile}.stress.example:443"));
                        let grant = interner
                            .compile_grant(
                                format!("org.stress.t{t}.p{iter}"),
                                entitlements,
                                None,
                                &policy,
                                dirs_for(iter),
                            )
                            .expect("compile grant");
                        assert!(grant.granted_hosts().contains(&format!(
                            "svc-{profile}.stress.example:443"
                        )));
                        // Drop immediately on every iteration to hammer `InternedRulesSlot::drop`.
                        drop(grant);
                    }
                });
            }
        });

        assert_eq!(interner.live_entry_count(), 0);
        assert_eq!(interner.total_slot_count(), 0);
        assert_eq!(interner.bucket_count(), 0);
    }

    #[test]
    fn restricted_deny_all_authority_denies_all_external_domains() {
        let dirs = dirs_for(42);
        let auth = PluginAuthority::restricted_deny_all("org.restricted.test", dirs.clone());
        assert_eq!(auth.plugin_id(), "org.restricted.test");
        assert_eq!(auth.container_dirs(), &dirs);

        let checker = auth.checker();
        assert!(checker.check_permission("service:call").is_err());
        assert!(checker.check_permission("net:https").is_err());
        assert!(checker.check_permission("sys:native-load").is_err());
        assert!(
            checker
                .check_net_connect(NetConnectTarget::new("api.example.com:443"))
                .is_err()
        );
        assert!(
            checker
                .check_net_listen(NetListenTarget::new("127.0.0.1:8080"))
                .is_err()
        );
        assert!(checker.check_env_var("PATH").is_err());
        assert!(
            checker
                .check_fs_path(Path::new("/etc/passwd"), FsAccessMode::Read)
                .is_err()
        );
        assert!(
            checker
                .check_fs_path(&dirs.data_dir.join("local.db"), FsAccessMode::Write)
                .is_ok()
        );
    }

    #[test]
    fn ipv4_mapped_ipv6_ssrf_is_canonicalized_and_denied() {
        let mut policy = PermissionPolicyConfig {
            preset: PermissionPreset::Standard,
            ..Default::default()
        };
        policy.allow_hosts.insert("api.example.com".to_owned());

        let grant = PermissionGrant::compile(
            "org.ssrf.v6",
            &PermissionEntitlements::default(),
            None,
            &policy,
            dirs_for(7),
        )
        .expect("compile grant");
        let checker = PermissionChecker::new(grant);

        for mapped in [
            "::ffff:169.254.169.254",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:192.168.1.10",
        ] {
            let ip: IpAddr = mapped.parse().unwrap();
            assert!(is_private_or_metadata_ip(ip));
            assert!(matches!(
                checker.check_net_connect(
                    NetConnectTarget::new("api.example.com:443").with_resolved_ip(ip)
                ),
                Err(PermissionError::Denied { ref permission, .. }) if permission == "net:private"
            ));
        }
    }

    #[test]
    fn grant_diff_upgrade_detects_all_escalations() {
        let dirs = dirs_for(99);
        let mut base_policy = PermissionPolicyConfig {
            preset: PermissionPreset::Standard,
            ..Default::default()
        };
        base_policy.allow_hosts.insert("api.example.com:443".to_owned());
        base_policy
            .allow_paths
            .insert(FsScopeRule::read("/var/data/shared"));

        let base = PermissionGrant::compile(
            "org.upgrade.plugin",
            &PermissionEntitlements::default(),
            None,
            &base_policy,
            dirs.clone(),
        )
        .expect("compile base");

        // Identical candidate -> no reapproval.
        let same = PermissionGrant::compile(
            "org.upgrade.plugin",
            &PermissionEntitlements::default(),
            None,
            &base_policy,
            dirs.clone(),
        )
        .expect("compile same");
        assert!(!base.diff_upgrade(&same).requires_reapproval());

        // Escalated candidate adds host, env, write path, custom perm, and private net.
        let mut next_policy = base_policy;
        next_policy.allow.insert("db.sqlite:write".to_owned());
        next_policy.allow_hosts.insert("exfil.evil.example:443".to_owned());
        next_policy.allow_env.insert("SECRET_KEY".to_owned());
        next_policy
            .allow_paths
            .insert(FsScopeRule::write("/var/data/shared"));
        next_policy.allow_private_net = true;

        let escalated = PermissionGrant::compile(
            "org.upgrade.plugin",
            &PermissionEntitlements::default(),
            None,
            &next_policy,
            dirs,
        )
        .expect("compile escalated");

        let diff = base.diff_upgrade(&escalated);
        assert!(diff.requires_reapproval());
        assert!(diff.added_permissions.contains("db.sqlite:write"));
        assert!(diff.added_permissions.contains("fs:write"));
        assert!(diff.added_hosts.contains("exfil.evil.example:443"));
        assert!(diff.added_env.contains("SECRET_KEY"));
        assert!(
            diff.added_paths
                .contains(&FsScopeRule::write("/var/data/shared"))
        );
        assert!(diff.escalated_private_ips);
        assert!(!diff.escalated_private_listen);
    }

    #[test]
    fn sys_native_load_dot_form_canonicalizes_and_is_denied() {
        assert_eq!(normalize_permission_id("sys.native-load"), "sys:native-load");
        let mut policy = PermissionPolicyConfig {
            preset: PermissionPreset::Trusted,
            ..Default::default()
        };
        policy.allow.insert("sys:native-load".to_owned());
        policy.deny.insert("sys.native-load".to_owned());

        let grant = PermissionGrant::compile(
            "org.native.deny",
            &PermissionEntitlements::default(),
            None,
            &policy,
            dirs_for(12),
        )
        .expect("compile grant");
        let checker = PermissionChecker::new(grant);
        assert!(checker.check_permission("sys:native-load").is_err());
        assert!(checker.check_permission("sys.native-load").is_err());
    }
}
