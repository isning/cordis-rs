//! Unified iOS/Android-style declarative sandbox permission engine for Cordis.
//!
//! Enforces a single fail-closed `PermissionGrant` + `PermissionChecker` model
//! across Wasmtime/WASI P2 and `deno_core` JS plugins, with:
//! - 3 presets (`Restricted`, `Standard`, `Trusted`)
//! - Strict precedence: `deny > allow > lock > preset`
//! - Lockfile upgrade diffing blocking silent privilege escalation
//! - SSRF private/loopback/metadata IP protection
//! - Canonicalized filesystem & symlink escape protection
//! - JS `ModuleLoader` import boundary enforcement
//! - Android-style third-party custom permissions & `CallerPermissionCheck`
//! - `LocalizedText` BCP 47 audit rendering with ANSI/control sanitization

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ops::Deref;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use cordis_plugin_abi::v1::{
    ContainerDirKind, PermissionEntitlements, PermissionLevel, validate_plugin_id,
};
use cordis_plugin_sdk::permissions::{CallerPermissionCheck, ContainerDirs};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Coarse-grained trust preset configured in `cordis.toml`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionPreset {
    /// Zero network, zero host FS, zero env, zero process. Scoped container
    /// directories (`data_dir`, `cache_dir`, `tmp_dir`) only.
    #[default]
    Restricted,
    /// Container directories + baseline service/event permissions; concrete
    /// host, env, and host-filesystem targets still require lockfile or
    /// explicit policy approval.
    Standard,
    /// Broad capability grants for first-party or operator-vetted plugins
    /// (including required manifest permissions); concrete host, listen, exec,
    /// env, and host-filesystem targets still require lockfile or explicit
    /// policy approval, and explicit `deny` rules always take highest precedence.
    Trusted,
}

/// Operator policy overrides from `cordis.toml` for one plugin or globally.
///
/// Precedence is strictly enforced as: `deny > allow > lock > preset`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionPolicyConfig {
    /// Base trust preset (defaults to [`PermissionPreset::Restricted`]).
    #[serde(default)]
    pub preset: PermissionPreset,
    /// Explicitly allowed permission IDs (`<namespace>:<action>`).
    #[serde(default)]
    pub allow: BTreeSet<String>,
    /// Explicitly denied permission IDs (highest precedence, never overridden).
    #[serde(default)]
    pub deny: BTreeSet<String>,
    /// Explicitly allowed network hosts (exact hostname or `host:port`).
    #[serde(default)]
    pub allow_hosts: BTreeSet<String>,
    /// Explicitly denied network hosts.
    #[serde(default)]
    pub deny_hosts: BTreeSet<String>,
    /// Explicitly allowed environment variable names.
    #[serde(default)]
    pub allow_env: BTreeSet<String>,
    /// Explicitly allowed additional host filesystem roots (beyond container dirs).
    #[serde(default)]
    pub allow_paths: BTreeSet<PathBuf>,
    /// Whether to permit private/loopback/link-local IP connections (default: `false`).
    #[serde(default)]
    pub allow_private_net: bool,
    /// Whether to permit private/loopback/link-local IP binding for `net:listen` (default: `false`).
    #[serde(default)]
    pub allow_private_listen: bool,
}

/// Persisted approval record in `permissions.lock.json` for one plugin.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionLockEntry {
    /// Canonical plugin ID.
    pub plugin_id: String,
    /// Content hash or version string of the approved artifact.
    pub artifact_digest: String,
    /// Approved built-in and custom permission IDs.
    #[serde(default)]
    pub approved_permissions: BTreeSet<String>,
    /// Approved network hosts.
    #[serde(default)]
    pub approved_hosts: BTreeSet<String>,
    /// Approved environment variables.
    #[serde(default)]
    pub approved_env: BTreeSet<String>,
    /// Approved filesystem targets (e.g. `fs.read` / `fs.write` paths).
    #[serde(default)]
    pub approved_paths: BTreeSet<String>,
    /// Whether private/loopback IP access was approved for outbound `net:connect`.
    #[serde(default)]
    pub allow_private_ips: bool,
    /// Whether private/loopback IP binding was approved for `net:listen`.
    #[serde(default)]
    pub allow_private_listen: bool,
}

/// Upgrade diff computed between a previously locked plugin entitlement set
/// and a newly installed/updated plugin manifest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PermissionUpgradeDiff {
    /// Newly requested permissions absent from the prior lock entry.
    pub added_permissions: BTreeSet<String>,
    /// Newly requested network hosts absent from the prior lock entry.
    pub added_hosts: BTreeSet<String>,
    /// Newly requested environment variables absent from the prior lock entry.
    pub added_env: BTreeSet<String>,
    /// Newly requested filesystem targets absent from the prior lock entry.
    pub added_paths: BTreeSet<String>,
    /// Whether `allow_private_ips` escalated from `false` to `true`.
    pub escalated_private_ips: bool,
    /// Whether `allow_private_listen` escalated from `false` to `true`.
    pub escalated_private_listen: bool,
}

impl PermissionUpgradeDiff {
    /// Returns `true` if the upgrade introduces any new permission, host,
    /// env var, filesystem path, or private-IP escalation and must be blocked
    /// pending explicit operator re-approval.
    pub fn requires_reapproval(&self) -> bool {
        !self.added_permissions.is_empty()
            || !self.added_hosts.is_empty()
            || !self.added_env.is_empty()
            || !self.added_paths.is_empty()
            || self.escalated_private_ips
            || self.escalated_private_listen
    }
}

/// Lockfile (`permissions.lock.json`) pinning approved entitlements per plugin.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionLockfile {
    /// Schema version of the lockfile (currently `1`).
    pub version: u32,
    /// Per-plugin approved entitlement snapshots keyed by `plugin_id`.
    #[serde(default)]
    pub plugins: BTreeMap<String, PermissionLockEntry>,
}

impl PermissionLockfile {
    /// Creates an empty v1 lockfile.
    pub fn new() -> Self {
        Self {
            version: 1,
            plugins: BTreeMap::new(),
        }
    }

    /// Computes the privilege escalation diff if `plugin_id` upgrades to
    /// `requested`.
    pub fn diff_upgrade(
        &self,
        plugin_id: &str,
        requested: &PermissionLockEntry,
    ) -> PermissionUpgradeDiff {
        let prev = if !requested.plugin_id.is_empty() && requested.plugin_id != plugin_id {
            None
        } else {
            self.plugins.get(plugin_id)
        };
        diff_lock_entries(prev, requested)
    }
}

/// Computes the privilege escalation diff between an optional prior lock entry
/// and a newly requested lock entry without requiring a full [`PermissionLockfile`].
pub fn diff_lock_entries(
    prev: Option<&PermissionLockEntry>,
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
    let req_paths: BTreeSet<String> = requested
        .approved_paths
        .iter()
        .map(|p| normalize_lock_path_entry(p))
        .collect();

    let Some(prev) = prev else {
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
    let prev_paths: BTreeSet<String> = prev
        .approved_paths
        .iter()
        .map(|p| normalize_lock_path_entry(p))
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FsPermissionEntryKind {
    Read,
    Write,
    Bare,
}

fn parse_fs_permission_entry(raw: &str) -> Option<(FsPermissionEntryKind, PathBuf)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed
        .strip_prefix("fs:write:")
        .or_else(|| trimmed.strip_prefix("fs.write:"))
    {
        return Some((
            FsPermissionEntryKind::Write,
            normalize_lexical_path(Path::new(rest.trim())),
        ));
    }
    if let Some(rest) = trimmed
        .strip_prefix("fs:read:")
        .or_else(|| trimmed.strip_prefix("fs.read:"))
    {
        return Some((
            FsPermissionEntryKind::Read,
            normalize_lexical_path(Path::new(rest.trim())),
        ));
    }
    Some((
        FsPermissionEntryKind::Bare,
        normalize_lexical_path(Path::new(trimmed)),
    ))
}

fn normalize_lock_path_entry(raw: &str) -> String {
    match parse_fs_permission_entry(raw) {
        Some((FsPermissionEntryKind::Read, path)) => format!("fs:read:{}", path.to_string_lossy()),
        Some((FsPermissionEntryKind::Write, path)) => {
            format!("fs:write:{}", path.to_string_lossy())
        }
        Some((FsPermissionEntryKind::Bare, path)) => path.to_string_lossy().into_owned(),
        None => String::new(),
    }
}

/// Builds a canonical [`PermissionLockEntry`] from manifest `entitlements`,
/// covering both `required` and `optional` declarations.
///
/// Expands `custom` targets (`<provider>:<perm>`) into `approved_permissions`
/// instead of recording the literal `"custom"`, and records target-scoped
/// `sys.exec` entries as `sys:exec:<target>` (or unscoped `sys:exec` when
/// `targets` is empty) so executable target changes trigger lockfile upgrade
/// re-approval.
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
        let canon = normalize_permission_id(&req.domain);
        match canon.as_str() {
            "net:connect" => {
                entry.approved_permissions.insert("net:connect".to_owned());
                for target in &req.targets {
                    entry.approved_hosts.insert(normalize_host(target));
                }
                if req.allow_private_ips {
                    entry.allow_private_ips = true;
                }
            }
            "net:listen" => {
                entry.approved_permissions.insert("net:listen".to_owned());
                for target in &req.targets {
                    let norm = normalize_host(target);
                    entry
                        .approved_permissions
                        .insert(format!("net:listen:{norm}"));
                }
                if req.allow_private_ips {
                    entry.allow_private_listen = true;
                }
            }
            "env:read" => {
                entry.approved_permissions.insert("env:read".to_owned());
                for target in &req.targets {
                    entry.approved_env.insert(target.clone());
                }
            }
            "fs:read" | "fs:write" => {
                entry.approved_permissions.insert(canon.clone());
                for target in &req.targets {
                    entry.approved_paths.insert(format!(
                        "{canon}:{}",
                        normalize_lexical_path(Path::new(target)).to_string_lossy()
                    ));
                }
            }
            "custom" => {
                for target in &req.targets {
                    entry
                        .approved_permissions
                        .insert(normalize_permission_id(target));
                }
            }
            "sys:exec" => {
                if req.targets.is_empty() {
                    entry.approved_permissions.insert("sys:exec".to_owned());
                } else {
                    for target in &req.targets {
                        entry
                            .approved_permissions
                            .insert(format!("sys:exec:{}", target.trim()));
                    }
                }
            }
            _ => {
                entry.approved_permissions.insert(canon);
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
/// Interned through [`intern_permission_rules`] so hundreds or thousands of
/// plugins sharing the same policy profile reuse one `Arc<SharedPermissionRules>`
/// and automatically release the weak-table entry when the last strong reference
/// drops.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct SharedPermissionRules {
    /// Active preset used during compilation.
    pub preset: PermissionPreset,
    /// Granted permission IDs (built-in and custom).
    pub granted_permissions: BTreeSet<String>,
    /// Explicitly denied permission IDs (always override grants).
    pub denied_permissions: BTreeSet<String>,
    /// Granted exact network hosts.
    pub granted_hosts: BTreeSet<String>,
    /// Explicitly denied network hosts.
    pub denied_hosts: BTreeSet<String>,
    /// Granted environment variables.
    pub granted_env: BTreeSet<String>,
    /// Granted extra filesystem roots (canonicalized where possible).
    pub granted_paths: BTreeSet<PathBuf>,
    /// Explicitly allowed write-accessible host filesystem root paths beyond `container_dirs`.
    pub granted_write_paths: BTreeSet<PathBuf>,
    /// Whether private/loopback/link-local IPs are allowed for outbound `net:connect`.
    pub allow_private_net: bool,
    /// Whether private/loopback/link-local IPs are allowed for `net:listen`.
    pub allow_private_listen: bool,
}

fn hash_permission_rules(rules: &SharedPermissionRules) -> u64 {
    let mut hasher = DefaultHasher::new();
    rules.hash(&mut hasher);
    hasher.finish()
}

impl Drop for SharedPermissionRules {
    fn drop(&mut self) {
        let hash = hash_permission_rules(self);
        let ptr_key = (self as *const SharedPermissionRules) as usize;
        GLOBAL_RULES_INTERNER.reclaim_bucket_nonblocking(hash);
        GLOBAL_COMPILED_RULES_CACHE.reclaim_entry_nonblocking(ptr_key);
    }
}

const INITIAL_SWEEP_WATERMARK: usize = 64;

#[derive(Debug)]
struct InternerState {
    buckets: HashMap<u64, Vec<Weak<SharedPermissionRules>>>,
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

/// Weak-interning table that deduplicates identical [`SharedPermissionRules`]
/// profiles across plugins and automatically reclaims dead entries.
#[derive(Debug, Default)]
pub struct PermissionRulesInterner {
    state: Mutex<InternerState>,
}

impl PermissionRulesInterner {
    /// Creates an empty weak-interning table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Interns `rules`, returning an existing `Arc<SharedPermissionRules>` when
    /// an identical live profile is already present, or inserting a new weak
    /// reference otherwise.
    pub fn intern(&self, rules: SharedPermissionRules) -> Arc<SharedPermissionRules> {
        let hash = hash_permission_rules(&rules);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(bucket) = state.buckets.get_mut(&hash) {
            let mut found: Option<Arc<SharedPermissionRules>> = None;
            bucket.retain(|weak| {
                let Some(strong) = weak.upgrade() else {
                    return false;
                };
                if found.is_none() && *strong == rules {
                    found = Some(strong);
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
        let arc = Arc::new(rules);
        state.buckets.entry(hash).or_default().push(Arc::downgrade(&arc));
        arc
    }

    /// Reclaims dead weak entries from a single hash bucket without blocking
    /// (used from `SharedPermissionRules::drop` so dropping inside a lock can
    /// never deadlock).
    fn reclaim_bucket_nonblocking(&self, hash: u64) {
        if let Ok(mut state) = self.state.try_lock() {
            let remove_bucket = if let Some(bucket) = state.buckets.get_mut(&hash) {
                bucket.retain(|weak| weak.strong_count() > 0);
                bucket.is_empty()
            } else {
                false
            };
            if remove_bucket {
                state.buckets.remove(&hash);
            }
        }
    }

    /// Sweeps all dead weak references across the entire table and removes empty
    /// buckets, returning the number of reclaimed dead entries.
    pub fn sweep(&self) -> usize {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut removed = 0usize;
        state.buckets.retain(|_, bucket| {
            let before = bucket.len();
            bucket.retain(|weak| weak.strong_count() > 0);
            removed += before - bucket.len();
            !bucket.is_empty()
        });
        state.next_sweep_len = state
            .buckets
            .len()
            .saturating_mul(2)
            .max(INITIAL_SWEEP_WATERMARK);
        removed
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

    /// Returns the total number of weak slots (live or dead) currently stored.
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

static GLOBAL_RULES_INTERNER: LazyLock<PermissionRulesInterner> =
    LazyLock::new(PermissionRulesInterner::new);

/// Interns `rules` in the process-wide weak-interning table so plugins sharing
/// an identical compiled policy profile share one `Arc<SharedPermissionRules>`.
pub fn intern_permission_rules(rules: SharedPermissionRules) -> Arc<SharedPermissionRules> {
    GLOBAL_RULES_INTERNER.intern(rules)
}

/// Sweeps any dead weak entries from the process-wide permission rules interner
/// and returns how many dead entries were reclaimed.
pub fn sweep_interned_permission_rules() -> usize {
    GLOBAL_RULES_INTERNER.sweep()
}

/// Returns the number of live deduplicated rule profiles in the process-wide
/// permission rules interner.
pub fn interned_permission_rule_count() -> usize {
    GLOBAL_RULES_INTERNER.live_entry_count()
}

/// Returns the total number of weak slots (live or dead) currently held in the
/// process-wide permission rules interner.
pub fn interned_permission_slot_count() -> usize {
    GLOBAL_RULES_INTERNER.total_slot_count()
}

/// Immutable compiled grant set for a single plugin generation.
///
/// Separates per-plugin identity (`plugin_id`, `container_dirs`) from the
/// weak-interned [`SharedPermissionRules`] profile so hundreds of plugins
/// sharing identical rules reuse a single `Arc<SharedPermissionRules>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionGrant {
    /// Canonical plugin ID.
    pub plugin_id: String,
    /// Scoped container directories always owned by this plugin.
    pub container_dirs: ContainerDirs,
    /// Weak-interned shared immutable rule profile.
    pub rules: Arc<SharedPermissionRules>,
}

impl Deref for PermissionGrant {
    type Target = SharedPermissionRules;

    fn deref(&self) -> &Self::Target {
        &self.rules
    }
}

impl PermissionGrant {
    /// Compiles a fail-closed [`PermissionGrant`] from validated manifest
    /// `entitlements`, optional `lock_entry`, operator `policy`, and
    /// `container_dirs` using strict `deny > allow > lock > preset` precedence.
    pub fn compile(
        plugin_id: impl Into<String>,
        entitlements: &PermissionEntitlements,
        lock_entry: Option<&PermissionLockEntry>,
        policy: &PermissionPolicyConfig,
        container_dirs: ContainerDirs,
    ) -> Result<Self, PermissionError> {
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
            }
            PermissionPreset::Trusted => {
                granted_permissions.insert("service:call".to_owned());
                granted_permissions.insert("service:provide".to_owned());
                granted_permissions.insert("event:emit".to_owned());
                granted_permissions.insert("event:subscribe".to_owned());
                granted_permissions.insert("net:https".to_owned());
                granted_permissions.insert("net:connect".to_owned());
                for req in &entitlements.required {
                    let canon = normalize_permission_id(&req.domain);
                    match canon.as_str() {
                        "custom" => {
                            for target in &req.targets {
                                granted_permissions.insert(normalize_permission_id(target));
                            }
                        }
                        c if c == "sys:exec" || c.starts_with("sys:exec:") => {
                            // Concrete executable targets (`sys:exec:<target>`) and unscoped
                            // `sys:exec` require explicit lockfile or `policy.allow` approval.
                        }
                        c if c == "net:listen" || c.starts_with("net:listen:") => {
                            // Concrete listen targets (`net:listen:<target>`) require
                            // explicit lockfile or `policy.allow` approval.
                            granted_permissions.insert("net:listen".to_owned());
                        }
                        _ => {
                            granted_permissions.insert(canon);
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
            let lock_fs_write_permitted = lock
                .approved_permissions
                .iter()
                .any(|p| normalize_permission_id_cow(p) == "fs:write");
            granted_hosts.extend(lock.approved_hosts.iter().map(|h| normalize_host(h)));
            granted_env.extend(lock.approved_env.iter().cloned());
            for entry in &lock.approved_paths {
                match parse_fs_permission_entry(entry) {
                    Some((FsPermissionEntryKind::Write, norm)) => {
                        granted_paths.insert(norm.clone());
                        granted_write_paths.insert(norm);
                    }
                    Some((FsPermissionEntryKind::Read, norm)) => {
                        granted_paths.insert(norm);
                    }
                    Some((FsPermissionEntryKind::Bare, norm)) => {
                        granted_paths.insert(norm.clone());
                        if lock_fs_write_permitted {
                            granted_write_paths.insert(norm);
                        }
                    }
                    None => {}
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
        granted_hosts.extend(policy.allow_hosts.iter().map(|h| normalize_host(h)));
        granted_env.extend(policy.allow_env.iter().cloned());
        let fs_write_permitted_before_paths = policy
            .allow
            .iter()
            .any(|p| normalize_permission_id_cow(p) == "fs:write");
        for p in &policy.allow_paths {
            let lossy = p.to_string_lossy();
            match parse_fs_permission_entry(&lossy) {
                Some((FsPermissionEntryKind::Write, norm)) => {
                    granted_permissions.insert("fs:read".to_owned());
                    granted_permissions.insert("fs:write".to_owned());
                    granted_paths.insert(norm.clone());
                    granted_write_paths.insert(norm);
                }
                Some((FsPermissionEntryKind::Read, norm)) => {
                    granted_permissions.insert("fs:read".to_owned());
                    granted_paths.insert(norm);
                }
                Some((FsPermissionEntryKind::Bare, _)) => {
                    let norm = normalize_lexical_path(p);
                    granted_permissions.insert("fs:read".to_owned());
                    granted_paths.insert(norm.clone());
                    if fs_write_permitted_before_paths {
                        granted_write_paths.insert(norm);
                    }
                }
                None => {}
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
            // Only strip a granted host entry when a deny rule completely subsumes it
            // (e.g. portless deny or exact same host:port). Port-specific denies against
            // a portless allow entry are enforced dynamically in `check_net_host`.
            granted_hosts.retain(|h| !denied_hosts.iter().any(|d| host_rule_matches(d, h)));
        }
        if denied_permissions.contains("net:private") {
            allow_private_net = false;
            allow_private_listen = false;
        }
        if denied_permissions.contains("net:listen") {
            allow_private_listen = false;
        }

        let rules = intern_permission_rules(SharedPermissionRules {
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
        });

        Ok(Self {
            plugin_id,
            container_dirs,
            rules,
        })
    }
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
/// (`fs.write`, `net.connect`, `env.read`, `sys.exec:<target>`) and
/// colon-separated policy IDs (`fs:write`, `net:connect`, `env:read`,
/// `sys:exec:<target>`) always match identically.
pub fn normalize_permission_id(perm_id: &str) -> String {
    normalize_permission_id_cow(perm_id).into_owned()
}

fn canonicalize_ip_addr(ip: IpAddr) -> IpAddr {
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
        // `%` is only valid as an RFC 6874 zone identifier on an IPv6 literal;
        // reject `%` on domain names and IPv4 literals to prevent truncation bypasses.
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

#[derive(Debug)]
struct CompiledHostRules {
    granted_hosts: Box<[CompiledHostRule]>,
    denied_hosts: Box<[CompiledHostRule]>,
    granted_listen: Box<[CompiledHostRule]>,
    denied_listen: Box<[CompiledHostRule]>,
}

impl CompiledHostRules {
    fn compile(rules: &SharedPermissionRules) -> Self {
        let granted_hosts = compile_host_rules(rules.granted_hosts.iter().map(String::as_str));
        let denied_hosts = compile_host_rules(rules.denied_hosts.iter().map(String::as_str));
        let granted_listen = compile_host_rules(
            rules
                .granted_permissions
                .iter()
                .filter_map(|p| p.strip_prefix("net:listen:")),
        );
        let denied_listen = compile_host_rules(
            rules
                .denied_permissions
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

type CompiledHostRulesCacheEntry = (Weak<SharedPermissionRules>, Weak<CompiledHostRules>);

#[derive(Debug)]
struct CompiledHostRulesCacheState {
    entries: HashMap<usize, CompiledHostRulesCacheEntry>,
    next_sweep_len: usize,
}

impl Default for CompiledHostRulesCacheState {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            next_sweep_len: INITIAL_SWEEP_WATERMARK,
        }
    }
}

#[derive(Debug, Default)]
struct CompiledHostRulesCache {
    state: Mutex<CompiledHostRulesCacheState>,
}

impl CompiledHostRulesCache {
    fn get_or_compile(&self, rules: &Arc<SharedPermissionRules>) -> Arc<CompiledHostRules> {
        let key = Arc::as_ptr(rules) as usize;
        {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((weak_rules, weak_compiled)) = state.entries.get(&key)
                && weak_rules
                    .upgrade()
                    .is_some_and(|live| Arc::ptr_eq(&live, rules))
                && let Some(compiled) = weak_compiled.upgrade()
            {
                return compiled;
            }
        }

        let compiled = Arc::new(CompiledHostRules::compile(rules));
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((weak_rules, weak_compiled)) = state.entries.get(&key)
            && weak_rules
                .upgrade()
                .is_some_and(|live| Arc::ptr_eq(&live, rules))
            && let Some(existing) = weak_compiled.upgrade()
        {
            return existing;
        }
        if state.entries.len() >= state.next_sweep_len {
            state.entries.retain(|_, (weak_rules, weak_compiled)| {
                weak_rules.strong_count() > 0 && weak_compiled.strong_count() > 0
            });
            state.next_sweep_len = state
                .entries
                .len()
                .saturating_mul(2)
                .max(INITIAL_SWEEP_WATERMARK);
        }
        state
            .entries
            .insert(key, (Arc::downgrade(rules), Arc::downgrade(&compiled)));
        compiled
    }

    fn reclaim_entry_nonblocking(&self, key: usize) {
        if let Ok(mut state) = self.state.try_lock() {
            let remove = state
                .entries
                .get(&key)
                .is_some_and(|(weak_rules, weak_compiled)| {
                    weak_rules.strong_count() == 0 || weak_compiled.strong_count() == 0
                });
            if remove {
                state.entries.remove(&key);
            }
        }
    }
}

static GLOBAL_COMPILED_RULES_CACHE: LazyLock<CompiledHostRulesCache> =
    LazyLock::new(CompiledHostRulesCache::default);

/// Unified fail-closed runtime permission checker shared by Wasmtime/WASI P2
/// and `deno_core` JS executors.
#[derive(Clone, Debug)]
pub struct PermissionChecker {
    grant: PermissionGrant,
    compiled_rules: Arc<CompiledHostRules>,
}

impl PermissionChecker {
    /// Constructs a checker backed by an immutable [`PermissionGrant`].
    pub fn new(grant: PermissionGrant) -> Self {
        let compiled_rules = GLOBAL_COMPILED_RULES_CACHE.get_or_compile(&grant.rules);
        Self {
            grant,
            compiled_rules,
        }
    }

    /// Constructs a checker directly from per-plugin identity (`plugin_id`,
    /// `container_dirs`) and a shared [`SharedPermissionRules`] handle.
    pub fn from_parts(
        plugin_id: impl Into<String>,
        container_dirs: ContainerDirs,
        rules: Arc<SharedPermissionRules>,
    ) -> Self {
        Self::new(PermissionGrant {
            plugin_id: plugin_id.into(),
            container_dirs,
            rules,
        })
    }

    /// Returns the underlying immutable [`PermissionGrant`].
    pub fn grant(&self) -> &PermissionGrant {
        &self.grant
    }

    /// Returns the canonical plugin ID governed by this checker.
    pub fn plugin_id(&self) -> &str {
        &self.grant.plugin_id
    }

    /// Returns the scoped container directories owned by this plugin.
    pub fn container_dirs(&self) -> &ContainerDirs {
        &self.grant.container_dirs
    }

    /// Returns the weak-interned [`SharedPermissionRules`] handle.
    pub fn rules(&self) -> &Arc<SharedPermissionRules> {
        &self.grant.rules
    }

    /// Checks whether a built-in or custom permission ID is granted.
    pub fn check_permission(&self, perm_id: &str) -> Result<(), PermissionError> {
        let canonical = normalize_permission_id_cow(perm_id);
        let canon = canonical.as_ref();
        if let Some(target) = canon.strip_prefix("net:listen:") {
            return self.check_net_listen(target, None);
        }
        if self.grant.denied_permissions.contains(canon)
            || (canon.starts_with("sys:exec:")
                && self.grant.denied_permissions.contains("sys:exec"))
        {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: canonical.into_owned(),
                resource: perm_id.to_owned(),
                reason: "explicitly denied by policy".to_owned(),
            });
        }
        if self.grant.granted_permissions.contains(canon)
            || (canon.starts_with("sys:exec:")
                && self.grant.granted_permissions.contains("sys:exec"))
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

    /// Checks inbound `net:listen` binding against explicit deny rules
    /// (including portless host denies), `allow_private_listen` enforcement,
    /// and granted `net:listen:<target>` entries.
    pub fn check_net_listen(
        &self,
        host: &str,
        port: Option<u16>,
    ) -> Result<(), PermissionError> {
        self.check_net_listen_with_ip(host, port, None)
    }

    /// Checks inbound `net:listen` binding against explicit deny rules
    /// (including portless host denies), `allow_private_listen` enforcement
    /// (including any caller-supplied `resolved_ip` for hostname bind targets),
    /// and granted `net:listen:<target>` entries.
    pub fn check_net_listen_with_ip(
        &self,
        host: &str,
        port: Option<u16>,
        resolved_ip: Option<IpAddr>,
    ) -> Result<(), PermissionError> {
        let Some((bare_host, host_port)) = parse_host_rule(host) else {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:listen".to_owned(),
                resource: host.to_owned(),
                reason: "invalid listen host".to_owned(),
            });
        };
        if port == Some(0) {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:listen".to_owned(),
                resource: host.to_owned(),
                reason: "port 0 is forbidden in listen check".to_owned(),
            });
        }
        if let (Some(hp), Some(p)) = (host_port, port)
            && hp != p
        {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:listen".to_owned(),
                resource: format!("{host} (port {p})"),
                reason: "conflicting ports in listen target".to_owned(),
            });
        }
        let effective_port = port.or(host_port);
        let format_resource = || format_host_port(&bare_host, effective_port);

        if self.grant.denied_permissions.contains("net:listen") {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:listen".to_owned(),
                resource: format_resource(),
                reason: "listen access explicitly denied by policy".to_owned(),
            });
        }

        if self
            .compiled_rules.denied_listen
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

        if let Some(ip) = resolved_ip {
            let canonical_ip = canonicalize_ip_addr(ip);
            if self
                .compiled_rules.denied_listen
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
            || resolved_ip.is_some_and(is_private_or_metadata_ip);
        if is_private_host && !self.grant.allow_private_listen {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:private".to_owned(),
                resource: format_resource(),
                reason: "private/loopback listen binding requires allow_private_listen".to_owned(),
            });
        }

        if self
            .compiled_rules.granted_listen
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

    /// Checks outbound network access with an explicit TLS/scheme flag so
    /// `deny: ["net:http"]` blocks only plaintext HTTP while allowing HTTPS,
    /// and portless hosts resolve to their scheme default port (`443` / `80`)
    /// so port-specific `deny_hosts` rules apply accurately.
    pub fn check_net_host_with_scheme(
        &self,
        host: &str,
        resolved_ip: Option<IpAddr>,
        is_https: bool,
    ) -> Result<(), PermissionError> {
        let parsed = parse_host_rule(host);
        if !is_https && self.grant.denied_permissions.contains("net:http") {
            let resource = match &parsed {
                Some((h, port)) => format_host_port(h, *port),
                None => normalize_host_fallback(host),
            };
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:http".to_owned(),
                resource,
                reason: "plaintext HTTP access explicitly denied by policy".to_owned(),
            });
        }
        let effective = match parsed {
            Some((bare_host, None)) => {
                let default_port = if is_https { 443 } else { 80 };
                Some((bare_host, Some(default_port)))
            }
            other => other,
        };
        self.check_net_host_parsed(effective, host, resolved_ip)
    }

    /// Checks outbound network access against host allowlist and SSRF private
    /// IP protection (scheme-agnostic; use [`Self::check_net_host_with_scheme`]
    /// when distinguishing plaintext `net:http` from `net:https`).
    pub fn check_net_host(
        &self,
        host: &str,
        resolved_ip: Option<IpAddr>,
    ) -> Result<(), PermissionError> {
        let parsed = parse_host_rule(host);
        self.check_net_host_parsed(parsed, host, resolved_ip)
    }

    fn check_net_host_parsed(
        &self,
        parsed: Option<(String, Option<u16>)>,
        raw_host: &str,
        resolved_ip: Option<IpAddr>,
    ) -> Result<(), PermissionError> {
        let Some((bare_host, target_port)) = parsed else {
            let normalized_host = normalize_host_fallback(raw_host);
            if normalized_host.is_empty() {
                return Err(PermissionError::Denied {
                    plugin_id: self.grant.plugin_id.clone(),
                    permission: "net:https".to_owned(),
                    resource: normalized_host,
                    reason: "empty host is forbidden".to_owned(),
                });
            }
            if self.grant.denied_permissions.contains("net:https")
                || self.grant.denied_permissions.contains("net:connect")
            {
                return Err(PermissionError::Denied {
                    plugin_id: self.grant.plugin_id.clone(),
                    permission: "net:https".to_owned(),
                    resource: normalized_host,
                    reason: "network access explicitly denied by policy".to_owned(),
                });
            }
            if let Some(ip) = resolved_ip
                && !self.grant.allow_private_net
                && is_private_or_metadata_ip(ip)
            {
                return Err(PermissionError::Denied {
                    plugin_id: self.grant.plugin_id.clone(),
                    permission: "net:private".to_owned(),
                    resource: format!("{normalized_host} ({ip})"),
                    reason: "SSRF protection blocked private, loopback, or metadata IP".to_owned(),
                });
            }
            if let Some(ip) = resolved_ip {
                let canonical_ip = canonicalize_ip_addr(ip);
                if self
                    .compiled_rules.denied_hosts
                    .iter()
                    .any(|rule| rule.matches_ip_deny(canonical_ip, None))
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

        let format_resource = || format_host_port(&bare_host, target_port);

        if self.grant.denied_permissions.contains("net:https")
            || self.grant.denied_permissions.contains("net:connect")
        {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:https".to_owned(),
                resource: format_resource(),
                reason: "network access explicitly denied by policy".to_owned(),
            });
        }

        if let Some(ip) = resolved_ip
            && !self.grant.allow_private_net
            && is_private_or_metadata_ip(ip)
        {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:private".to_owned(),
                resource: format!("{} ({ip})", format_resource()),
                reason: "SSRF protection blocked private, loopback, or metadata IP".to_owned(),
            });
        }

        // Block localhost / local / internal hostnames unless private net is allowed.
        if !self.grant.allow_private_net && is_private_hostname(&bare_host) {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "net:private".to_owned(),
                resource: format_resource(),
                reason: "SSRF protection blocked private/local hostname".to_owned(),
            });
        }

        // Also block raw IP literals in `host` (including `host:port`, `[::1]`,
        // `[::1]:port`) if they are private/metadata.
        if !self.grant.allow_private_net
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

        if self
            .compiled_rules.denied_hosts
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

        if let Some(ip) = resolved_ip {
            let canonical_ip = canonicalize_ip_addr(ip);
            if self
                .compiled_rules.denied_hosts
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

        if self
            .compiled_rules.granted_hosts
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
    pub fn check_fs_path(&self, path: &Path, write: bool) -> Result<PathBuf, PermissionError> {
        let perm = if write { "fs:write" } else { "fs:read" };
        if self.grant.denied_permissions.contains(perm) {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: perm.to_owned(),
                resource: path.display().to_string(),
                reason: "filesystem access explicitly denied by policy".to_owned(),
            });
        }

        // Resolve all symlinks (including dangling symlinks and `symlink/missing/..`)
        // component-by-component; fail-closed on loops or inspection errors.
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

        let allowed_roots = if write {
            &self.grant.granted_write_paths
        } else {
            &self.grant.granted_paths
        };
        for allowed_root in allowed_roots {
            if let Ok(norm_root) = resolve_with_symlink_check(allowed_root)
                && confined_path_starts_with(&resolved, &norm_root)
            {
                if write && !self.grant.granted_permissions.contains("fs:write") {
                    return Err(PermissionError::Denied {
                        plugin_id: self.grant.plugin_id.clone(),
                        permission: "fs:write".to_owned(),
                        resource: path.display().to_string(),
                        reason: "write access outside container dirs requires `fs:write` permission"
                            .to_owned(),
                    });
                }
                if !write && !self.grant.granted_permissions.contains("fs:read") {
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
        if self.grant.denied_permissions.contains("env:read") {
            return Err(PermissionError::Denied {
                plugin_id: self.grant.plugin_id.clone(),
                permission: "env:read".to_owned(),
                resource: key.to_owned(),
                reason: "env access explicitly denied by policy".to_owned(),
            });
        }
        if self.grant.granted_env.contains(key) {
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
    /// so `deno_core` plugins cannot import arbitrary host files, remote URLs,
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

        // Check for URL scheme (case-insensitive) via WHATWG `url::Url`.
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

        // Reject raw absolute paths.
        if specifier.starts_with('/') {
            return Err(deny("JS module specifier contains forbidden absolute path"));
        }

        // Split `?query` and `#fragment` BEFORE percent-decoding so `%3f`/`%23`
        // stay literal path bytes rather than truncating traversal suffixes.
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

        // Check relative paths (including `./` and `../`) against `plugin_root`.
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
        // Always verify bare specifiers cannot escape `plugin_root` through any
        // symlink component (including intermediate directory symlinks).
        let bare_candidate = root.join(&decoded);
        let target = resolve_with_symlink_check(&bare_candidate).map_err(deny)?;
        if !confined_path_starts_with(&target, &root) {
            return Err(deny("JS module import escapes plugin package root via symlink"));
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
            let desc = req.reason.resolve(locale);
            if req.domain == "custom" {
                for target in &req.targets {
                    items.push(PermissionAuditItem {
                        id: target.clone(),
                        level: PermissionLevel::Dangerous,
                        description: desc.clone(),
                        granted: self.check_permission(target).is_ok(),
                    });
                }
                continue;
            }
            let canon_domain = normalize_permission_id_cow(&req.domain);
            let level = if matches!(
                canon_domain.as_ref(),
                "fs:write" | "net:connect" | "net:listen" | "env:read" | "sys:exec"
            ) || (canon_domain.contains(':') && canon_domain != "fs:read")
            {
                PermissionLevel::Dangerous
            } else {
                PermissionLevel::Normal
            };
            let granted = match canon_domain.as_ref() {
                "net:connect" => {
                    (!req.allow_private_ips || self.grant.allow_private_net)
                        && if req.targets.is_empty() {
                            self.check_permission(&canon_domain).is_ok()
                        } else {
                            req.targets
                                .iter()
                                .all(|target| self.check_net_host(target, None).is_ok())
                        }
                }
                "net:listen" => {
                    (!req.allow_private_ips || self.grant.allow_private_listen)
                        && if req.targets.is_empty() {
                            self.check_permission(&canon_domain).is_ok()
                        } else {
                            req.targets
                                .iter()
                                .all(|target| self.check_net_listen(target, None).is_ok())
                        }
                }
                "env:read" if !req.targets.is_empty() => req
                    .targets
                    .iter()
                    .all(|target| self.check_env_var(target).is_ok()),
                "fs:read" if !req.targets.is_empty() => req.targets.iter().all(|target| {
                    let resolved = self.resolve_audit_fs_target(target);
                    self.check_fs_path(&resolved, false).is_ok()
                }),
                "fs:write" if !req.targets.is_empty() => req.targets.iter().all(|target| {
                    let resolved = self.resolve_audit_fs_target(target);
                    self.check_fs_path(&resolved, true).is_ok()
                }),
                "sys:exec" if !req.targets.is_empty() => req.targets.iter().all(|target| {
                    let specific = format!("sys:exec:{}", target.trim());
                    self.check_permission(&specific).is_ok()
                }),
                _ => self.check_permission(&canon_domain).is_ok(),
            };
            items.push(PermissionAuditItem {
                id: req.domain.clone(),
                level,
                description: desc,
                granted,
            });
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
    match ip {
        IpAddr::V4(v4) => is_private_v4(v4),
        IpAddr::V6(v6) => is_private_v6(v6),
    }
}

fn is_private_v4(ip: Ipv4Addr) -> bool {
    use ipnet::Ipv4Net;
    use std::sync::LazyLock;

    static BLOCKED_V4: LazyLock<Vec<Ipv4Net>> = LazyLock::new(|| {
        [
            "0.0.0.0/8",          // "This network"
            "10.0.0.0/8",         // RFC 1918
            "100.64.0.0/10",      // CGNAT (RFC 6598)
            "127.0.0.0/8",        // Loopback
            "169.254.0.0/16",     // Link-local & cloud metadata (AWS/GCP/Azure)
            "172.16.0.0/12",      // RFC 1918
            "192.0.0.0/24",       // IETF protocol assignments
            "192.0.2.0/24",       // TEST-NET-1
            "192.168.0.0/16",     // RFC 1918
            "198.18.0.0/15",      // Benchmarking
            "198.51.100.0/24",    // TEST-NET-2
            "203.0.113.0/24",     // TEST-NET-3
            "224.0.0.0/4",        // Multicast
            "240.0.0.0/4",        // Reserved & broadcast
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
            "::/128",          // Unspecified
            "::1/128",         // Loopback
            "100::/64",        // Discard-Only (RFC 6666)
            "64:ff9b:1::/48",  // Local-use NAT64 (RFC 8215)
            "2001::/32",       // Teredo
            "2001:2::/48",     // Benchmarking (RFC 5180)
            "2001:10::/28",    // ORCHID
            "2001:20::/28",    // ORCHIDv2
            "2001:db8::/32",   // Documentation
            "3fff::/20",       // Documentation (RFC 9637)
            "5f00::/16",       // SRv6 (RFC 9602)
            "fc00::/7",        // Unique local (ULA)
            "fe80::/10",       // Link-local
            "fec0::/10",       // Deprecated site-local
            "ff00::/8",        // Multicast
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

/// Resolves `path` component-by-component, following symlinks and Windows
/// reparse points (including dangling symlinks and links preceding `..`) with
/// a strict hop cap. Rejects UNC/device prefixes before touching the filesystem
/// and fails closed on symlink loops or metadata errors.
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
mod interning_tests {
    use super::*;

    fn dirs_for(idx: usize) -> ContainerDirs {
        let base = PathBuf::from(format!("/tmp/cordis-intern-test/plugin-{idx}"));
        ContainerDirs {
            data_dir: base.join("data"),
            cache_dir: base.join("cache"),
            tmp_dir: base.join("tmp"),
        }
    }

    #[test]
    fn identical_rules_deduplicate_across_1000_grants_and_reclaim_on_drop() {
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
        let checkers: Vec<PermissionChecker> = (0..1_000)
            .map(|i| {
                let grant = PermissionGrant::compile(
                    format!("org.invariant.plugin{i}"),
                    &entitlements,
                    None,
                    &policy,
                    dirs_for(i),
                )
                .expect("compile grant");
                PermissionChecker::new(grant)
            })
            .collect();

        // All 1,000 grants share the exact same Arc<SharedPermissionRules> allocation
        // while retaining distinct per-plugin IDs and container directories.
        let first_rules = Arc::clone(checkers[0].rules());
        let weak_probe = Arc::downgrade(&first_rules);
        for (i, checker) in checkers.iter().enumerate() {
            assert!(
                Arc::ptr_eq(&first_rules, checker.rules()),
                "grant {i} did not deduplicate to the shared SharedPermissionRules Arc"
            );
            assert_eq!(checker.plugin_id(), format!("org.invariant.plugin{i}"));
            assert_eq!(checker.container_dirs(), &dirs_for(i));
            assert!(checker.check_env_var("CORDIS_INTERN_TOKEN").is_ok());
        }
        // 1,000 checkers + `first_rules` local handle.
        assert_eq!(Arc::strong_count(&first_rules), 1_001);

        // Distinct policy produces a distinct Arc<SharedPermissionRules>.
        let mut alt_policy = policy.clone();
        alt_policy.deny.insert("event:emit".to_owned());
        let alt_grant = PermissionGrant::compile(
            "org.invariant.distinct",
            &entitlements,
            None,
            &alt_policy,
            dirs_for(9999),
        )
        .expect("compile alt grant");
        assert!(!Arc::ptr_eq(&first_rules, &alt_grant.rules));

        // Dropping all 1,000 checkers and `first_rules` reclaims the weak entry.
        drop(checkers);
        drop(first_rules);
        assert!(
            weak_probe.upgrade().is_none(),
            "SharedPermissionRules Arc must drop once all strong grants drop"
        );
        // Automatic reclamation on drop + sweep leaves zero dead entries for this profile.
        let _ = sweep_interned_permission_rules();

        // Recompiling the same profile after reclamation allocates a fresh Arc.
        let fresh = PermissionGrant::compile(
            "org.invariant.fresh",
            &entitlements,
            None,
            &policy,
            dirs_for(10_000),
        )
        .expect("compile fresh grant");
        assert_eq!(Arc::strong_count(&fresh.rules), 1);
        drop(fresh);
        drop(alt_grant);
    }

    #[test]
    fn isolated_interner_tracks_live_entries_and_sweeps_dead_slots() {
        let interner = PermissionRulesInterner::new();
        assert_eq!(interner.live_entry_count(), 0);
        assert_eq!(interner.total_slot_count(), 0);

        let mut rules_a = SharedPermissionRules::default();
        rules_a.preset = PermissionPreset::Standard;
        rules_a.granted_permissions.insert("service:call".to_owned());

        let mut rules_b = SharedPermissionRules::default();
        rules_b.preset = PermissionPreset::Restricted;

        let a1 = interner.intern(rules_a.clone());
        let a2 = interner.intern(rules_a);
        let b1 = interner.intern(rules_b);

        assert!(Arc::ptr_eq(&a1, &a2));
        assert!(!Arc::ptr_eq(&a1, &b1));
        assert_eq!(interner.live_entry_count(), 2);

        drop(a1);
        assert_eq!(interner.live_entry_count(), 2);
        drop(a2);
        assert_eq!(interner.live_entry_count(), 1);
        let swept = interner.sweep();
        assert_eq!(swept, 1);
        assert_eq!(interner.total_slot_count(), 1);

        drop(b1);
        assert_eq!(interner.live_entry_count(), 0);
        assert_eq!(interner.sweep(), 1);
        assert_eq!(interner.total_slot_count(), 0);
        assert_eq!(interner.bucket_count(), 0);
    }

    #[test]
    fn compiled_host_rules_are_deduplicated_cloned_o1_and_reclaimed_on_drop() {
        let entitlements = PermissionEntitlements::default();
        let mut policy = PermissionPolicyConfig::default();
        policy.preset = PermissionPreset::Standard;
        policy
            .allow_hosts
            .insert("api.dedup.example.com".to_owned());
        policy.allow.insert("net:listen:127.0.0.1:8080".to_owned());
        policy
            .deny
            .insert("net:https:blocked.dedup.example.com".to_owned());

        let dirs = |i: usize| ContainerDirs {
            data_dir: PathBuf::from(format!("/tmp/cordis-dedup-{i}/data")),
            cache_dir: PathBuf::from(format!("/tmp/cordis-dedup-{i}/cache")),
            tmp_dir: PathBuf::from(format!("/tmp/cordis-dedup-{i}/tmp")),
        };

        let checkers: Vec<PermissionChecker> = (0..128)
            .map(|i| {
                let grant = PermissionGrant::compile(
                    format!("org.dedup.plugin.{i}"),
                    &entitlements,
                    None,
                    &policy,
                    dirs(i),
                )
                .expect("compile grant");
                PermissionChecker::new(grant)
            })
            .collect();

        let first_compiled = Arc::clone(&checkers[0].compiled_rules);
        let weak_compiled = Arc::downgrade(&first_compiled);
        let rules_ptr = Arc::as_ptr(checkers[0].rules()) as usize;

        for checker in &checkers[1..] {
            assert!(
                Arc::ptr_eq(&first_compiled, &checker.compiled_rules),
                "all checkers sharing interned SharedPermissionRules must share one CompiledHostRules"
            );
        }
        let cloned = checkers[0].clone();
        assert!(Arc::ptr_eq(&first_compiled, &cloned.compiled_rules));
        drop(cloned);
        drop(first_compiled);
        drop(checkers);

        assert!(
            weak_compiled.upgrade().is_none(),
            "CompiledHostRules Arc must drop once all checkers drop"
        );
        let cache_has_entry = GLOBAL_COMPILED_RULES_CACHE
            .state
            .lock()
            .unwrap()
            .entries
            .contains_key(&rules_ptr);
        assert!(
            !cache_has_entry,
            "SharedPermissionRules::drop must reclaim its weak cache entry"
        );
    }

    #[test]
    fn sys_native_load_dot_alias_normalizes_and_blocks_native_load() {
        assert_eq!(normalize_permission_id("sys.native-load"), "sys:native-load");
        assert!(matches!(
            normalize_permission_id_cow("sys:native-load"),
            Cow::Borrowed("sys:native-load")
        ));

        let entitlements = PermissionEntitlements::default();
        let mut policy = PermissionPolicyConfig::default();
        policy.preset = PermissionPreset::Trusted;
        policy.deny.insert("sys.native-load".to_owned());

        let dirs = ContainerDirs {
            data_dir: PathBuf::from("/tmp/cordis-native-deny/data"),
            cache_dir: PathBuf::from("/tmp/cordis-native-deny/cache"),
            tmp_dir: PathBuf::from("/tmp/cordis-native-deny/tmp"),
        };
        let grant = PermissionGrant::compile(
            "org.invariant.native-deny",
            &entitlements,
            None,
            &policy,
            dirs,
        )
        .expect("compile grant");
        assert!(grant.denied_permissions.contains("sys:native-load"));

        let checker = PermissionChecker::new(grant);
        assert!(checker.check_permission("sys:native-load").is_err());
        assert!(checker.check_permission("sys.native-load").is_err());
    }

    #[test]
    fn interner_and_compiled_cache_adapt_sweep_watermark_and_prune_dead_entries() {
        let make_rule = |i: usize| {
            let mut r = SharedPermissionRules::default();
            r.granted_hosts.insert(format!("host-{i}.example.com"));
            r
        };

        // 1. PermissionRulesInterner: live growth doubles watermark (64 -> 128)
        //    and explicit sweep() resets it when table shrinks.
        let interner = PermissionRulesInterner::new();
        let live_rules: Vec<Arc<SharedPermissionRules>> = (0..70)
            .map(|i| interner.intern(make_rule(i)))
            .collect();
        assert_eq!(interner.live_entry_count(), 70);
        assert_eq!(interner.state.lock().unwrap().next_sweep_len, 128);
        drop(live_rules);
        assert_eq!(interner.sweep(), 70);
        assert_eq!(interner.bucket_count(), 0);
        assert_eq!(interner.state.lock().unwrap().next_sweep_len, 64);

        // Dead entries in an isolated interner are pruned when hitting the 64 watermark.
        for i in 0..64 {
            let _ = interner.intern(make_rule(1_000 + i));
        }
        assert_eq!(interner.bucket_count(), 64);
        assert_eq!(interner.live_entry_count(), 0);
        let survivor = interner.intern(make_rule(2_000));
        assert_eq!(interner.bucket_count(), 1);
        assert_eq!(interner.live_entry_count(), 1);
        assert_eq!(interner.state.lock().unwrap().next_sweep_len, 64);
        drop(survivor);

        // 2. CompiledHostRulesCache: live growth doubles watermark (64 -> 128)
        //    and dead compiled entries are pruned when hitting the watermark.
        let cache = CompiledHostRulesCache::default();
        let kept_rules: Vec<Arc<SharedPermissionRules>> =
            (0..70).map(|i| Arc::new(make_rule(3_000 + i))).collect();
        let kept_compiled: Vec<Arc<CompiledHostRules>> = kept_rules
            .iter()
            .map(|r| cache.get_or_compile(r))
            .collect();
        assert_eq!(cache.state.lock().unwrap().entries.len(), 70);
        assert_eq!(cache.state.lock().unwrap().next_sweep_len, 128);
        drop(kept_compiled);
        drop(kept_rules);

        let cache2 = CompiledHostRulesCache::default();
        let transient_rules: Vec<Arc<SharedPermissionRules>> =
            (0..64).map(|i| Arc::new(make_rule(4_000 + i))).collect();
        for r in &transient_rules {
            let _ = cache2.get_or_compile(r);
        }
        assert_eq!(cache2.state.lock().unwrap().entries.len(), 64);
        let final_rule = Arc::new(make_rule(5_000));
        let _final_compiled = cache2.get_or_compile(&final_rule);
        assert_eq!(cache2.state.lock().unwrap().entries.len(), 1);
        assert_eq!(cache2.state.lock().unwrap().next_sweep_len, 64);
    }
}
