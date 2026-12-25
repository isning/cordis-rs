//! Host-side `cordis.toml` permission policy loader, `cordis.permissions.lock.json` persistence,
//! and hot-reload privilege-escalation blocking (#279 & #280).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cordis_bundle::{MAX_BUNDLE_MANIFEST_BYTES, safe_fs};
use cordis_permissions::{
    PermissionChecker, PermissionError, PermissionGrant, PermissionLockEntry, PermissionLockfile,
    PermissionPolicyConfig, PermissionPolicyInterner, PermissionPreset, PermissionUpgradeDiff,
    PluginAuthority,
};
use cordis_permissions_contract::{
    ContainerDirs, FsScopeRule, PermissionEntitlements, validate_plugin_id,
};
use serde::Deserialize;
use thiserror::Error;

/// Structured errors for host permission policy loading, lockfile I/O, and hot-reload gating.
#[derive(Debug, Error)]
pub enum PermissionHostError {
    /// Reading or writing a policy or lockfile failed.
    #[error("permission store I/O failed for `{path}`: {source}")]
    Io {
        /// File path involved.
        path: PathBuf,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },
    /// Parsing `cordis.toml` failed.
    #[error("failed to parse cordis.toml permissions policy: {0}")]
    TomlParse(#[from] toml::de::Error),
    /// Parsing or serializing `cordis.permissions.lock.json` failed.
    #[error("failed to parse or serialize permissions lockfile: {0}")]
    LockJson(#[from] serde_json::Error),
    /// Manifest validation or grant compilation failed.
    #[error("permission compilation failed: {0}")]
    Compile(#[from] PermissionError),
    /// Lockfile schema version is not supported by this host.
    #[error("unsupported permissions lockfile version {0} (expected 1)")]
    UnsupportedLockfileVersion(u32),
    /// Hot-reload requested permissions beyond the locked approval set.
    #[error(
        "hot-reload privilege escalation blocked for `{plugin_id}` (added perms: {:?}, hosts: {:?}, env: {:?}, paths: {:?}, escalated_private_ips: {}, escalated_private_listen: {})",
        diff.added_permissions,
        diff.added_hosts,
        diff.added_env,
        diff.added_paths,
        diff.escalated_private_ips,
        diff.escalated_private_listen
    )]
    PrivilegeEscalationBlocked {
        /// Plugin ID attempting an unapproved upgrade.
        plugin_id: String,
        /// Structured diff of newly requested permissions/hosts/env/paths.
        diff: Box<PermissionUpgradeDiff>,
    },
}

/// Top-level `cordis.toml` snippet covering `[permissions]` and `[permissions.plugins.<id>]`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct HostCordisToml {
    /// Global and per-plugin permission policy table.
    #[serde(default)]
    pub permissions: HostPermissionsConfig,
}

/// Declarative `[permissions]` section in `cordis.toml`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostPermissionsConfig {
    /// Default security preset (`restricted`, `standard`, or `trusted`).
    #[serde(default)]
    pub preset: PermissionPreset,
    /// Global allowed permission IDs.
    #[serde(default)]
    pub allow: BTreeSet<String>,
    /// Global denied permission IDs (highest precedence).
    #[serde(default)]
    pub deny: BTreeSet<String>,
    /// Global allowed network hosts.
    #[serde(default)]
    pub allow_hosts: BTreeSet<String>,
    /// Global denied network hosts.
    #[serde(default)]
    pub deny_hosts: BTreeSet<String>,
    /// Global allowed environment variable keys.
    #[serde(default)]
    pub allow_env: BTreeSet<String>,
    /// Global allowed extra filesystem scope rules (read/write).
    #[serde(default, deserialize_with = "deserialize_fs_scope_rules")]
    pub allow_paths: BTreeSet<FsScopeRule>,
    /// Global private/loopback IP override (default `false`).
    #[serde(default)]
    pub allow_private_net: bool,
    /// Global private/loopback listen bind override (default `false`).
    #[serde(default)]
    pub allow_private_listen: bool,
    /// Per-plugin policy overrides keyed by canonical `plugin_id`.
    #[serde(default)]
    pub plugins: BTreeMap<String, PluginPermissionOverride>,
}

/// Per-plugin override table `[permissions.plugins."<plugin_id>"]` in `cordis.toml`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginPermissionOverride {
    /// Optional preset override for this specific plugin.
    #[serde(default)]
    pub preset: Option<PermissionPreset>,
    /// Additional allowed permission IDs.
    #[serde(default)]
    pub allow: BTreeSet<String>,
    /// Explicitly denied permission IDs (always wins over allow/lock/preset).
    #[serde(default)]
    pub deny: BTreeSet<String>,
    /// Additional allowed network hosts.
    #[serde(default)]
    pub allow_hosts: BTreeSet<String>,
    /// Explicitly denied network hosts.
    #[serde(default)]
    pub deny_hosts: BTreeSet<String>,
    /// Additional allowed environment variables.
    #[serde(default)]
    pub allow_env: BTreeSet<String>,
    /// Additional allowed extra filesystem scope rules (read/write).
    #[serde(default, deserialize_with = "deserialize_fs_scope_rules")]
    pub allow_paths: BTreeSet<FsScopeRule>,
    /// Optional per-plugin private IP override.
    #[serde(default)]
    pub allow_private_net: Option<bool>,
    /// Optional per-plugin private/loopback listen bind override.
    #[serde(default)]
    pub allow_private_listen: Option<bool>,
}

/// Accepts either structured `{ mode = "read"|"write", path = "..." }` tables or
/// shorthand string paths (defaulting to read-only `FsScopeRule::read`) in `cordis.toml`.
fn deserialize_fs_scope_rules<'de, D>(deserializer: D) -> Result<BTreeSet<FsScopeRule>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RuleOrPath {
        Rule(FsScopeRule),
        Path(PathBuf),
    }

    let items = Vec::<RuleOrPath>::deserialize(deserializer)?;
    let mut set = BTreeSet::new();
    for item in items {
        match item {
            RuleOrPath::Rule(rule) => {
                set.insert(rule);
            }
            RuleOrPath::Path(path) => {
                set.insert(FsScopeRule::read(path));
            }
        }
    }
    Ok(set)
}

impl HostPermissionsConfig {
    /// Parses `[permissions]` from a `cordis.toml` string.
    pub fn from_toml_str(raw: &str) -> Result<Self, PermissionHostError> {
        let parsed: HostCordisToml = toml::from_str(raw)?;
        Ok(parsed.permissions)
    }

    /// Reads and parses `[permissions]` from a `cordis.toml` file on disk.
    pub fn from_toml_file(path: &Path) -> Result<Self, PermissionHostError> {
        let raw = read_bounded_utf8_file_nofollow(path, MAX_BUNDLE_MANIFEST_BYTES).map_err(
            |source| PermissionHostError::Io {
                path: path.to_path_buf(),
                source,
            },
        )?;
        Self::from_toml_str(&raw)
    }

    /// Resolves the effective [`PermissionPolicyConfig`] for `plugin_id`, merging global defaults
    /// with any per-plugin override while preserving `deny > allow > lock > preset` semantics.
    pub fn effective_policy_for(&self, plugin_id: &str) -> PermissionPolicyConfig {
        let mut policy = PermissionPolicyConfig {
            preset: self.preset,
            allow: self.allow.clone(),
            deny: self.deny.clone(),
            allow_hosts: self.allow_hosts.clone(),
            deny_hosts: self.deny_hosts.clone(),
            allow_env: self.allow_env.clone(),
            allow_paths: self.allow_paths.clone(),
            allow_private_net: self.allow_private_net,
            allow_private_listen: self.allow_private_listen,
        };

        if let Some(ov) = self.plugins.get(plugin_id) {
            if let Some(preset) = ov.preset {
                policy.preset = preset;
            }
            policy.allow.extend(ov.allow.iter().cloned());
            policy.deny.extend(ov.deny.iter().cloned());
            policy.allow_hosts.extend(ov.allow_hosts.iter().cloned());
            policy.deny_hosts.extend(ov.deny_hosts.iter().cloned());
            policy.allow_env.extend(ov.allow_env.iter().cloned());
            policy.allow_paths.extend(ov.allow_paths.iter().cloned());
            if let Some(private_net) = ov.allow_private_net {
                policy.allow_private_net = private_net;
            }
            if let Some(private_listen) = ov.allow_private_listen {
                policy.allow_private_listen = private_listen;
            }
        }

        policy
    }
}

/// Persistent host permission store backing `cordis.permissions.lock.json` and hot-reload gating.
///
/// # Single-Writer Ownership
/// `HostPermissionStore` assumes single-writer ownership of `cordis.permissions.lock.json`:
/// in-process callers should wrap it in a `RwLock` or `Mutex`, and multi-process hosts must
/// serialize writes externally so concurrent `save()` calls do not clobber each other's updates.
#[derive(Debug, Clone)]
pub struct HostPermissionStore {
    lockfile_path: PathBuf,
    policy: HostPermissionsConfig,
    lockfile: PermissionLockfile,
}

impl HostPermissionStore {
    /// Opens an existing `cordis.permissions.lock.json` or initializes an empty one if absent.
    pub fn open(
        lockfile_path: impl Into<PathBuf>,
        policy: HostPermissionsConfig,
    ) -> Result<Self, PermissionHostError> {
        let lockfile_path = lockfile_path.into();
        let lockfile: PermissionLockfile =
            match read_bounded_utf8_file_nofollow(&lockfile_path, MAX_BUNDLE_MANIFEST_BYTES) {
                Ok(raw) => serde_json::from_str(&raw)?,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => PermissionLockfile::new(),
                Err(source) => {
                    return Err(PermissionHostError::Io {
                        path: lockfile_path,
                        source,
                    });
                }
            };
        if lockfile.schema_version != 1 {
            return Err(PermissionHostError::UnsupportedLockfileVersion(
                lockfile.schema_version,
            ));
        }
        for (key, entry) in &lockfile.plugins {
            if !entry.plugin_id.is_empty() && entry.plugin_id != *key {
                return Err(PermissionHostError::Compile(
                    PermissionError::InvalidManifest {
                        plugin_id: key.clone(),
                        reason: format!(
                            "lockfile entry for plugin '{key}' has mismatched plugin_id '{}'",
                            entry.plugin_id
                        ),
                    },
                ));
            }
        }
        Ok(Self {
            lockfile_path,
            policy,
            lockfile,
        })
    }

    /// Returns a reference to the current in-memory lockfile.
    pub fn lockfile(&self) -> &PermissionLockfile {
        &self.lockfile
    }

    /// Returns a reference to the loaded `cordis.toml` host permissions configuration.
    pub fn policy(&self) -> &HostPermissionsConfig {
        &self.policy
    }

    /// Resolves the effective [`PermissionPolicyConfig`] for `plugin_id`.
    pub fn effective_policy_for(&self, plugin_id: &str) -> PermissionPolicyConfig {
        self.policy.effective_policy_for(plugin_id)
    }

    /// Persists the lockfile atomically to disk via `tempfile::NamedTempFile`
    /// (`0o600`, `sync_all`, automatic cleanup on error, cross-platform atomic persist, and
    /// parent-directory `fsync` on Unix).
    pub fn save(&self) -> Result<(), PermissionHostError> {
        use std::io::Write as _;

        let parent = self
            .lockfile_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|source| PermissionHostError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
        let serialized = serde_json::to_string_pretty(&self.lockfile)?;
        let mut tmp = tempfile::Builder::new()
            .prefix(".cordis-permissions-lock-")
            .tempfile_in(parent)
            .map_err(|source| PermissionHostError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        tmp.as_file_mut()
            .write_all(serialized.as_bytes())
            .and_then(|()| tmp.as_file().sync_all())
            .map_err(|source| PermissionHostError::Io {
                path: tmp.path().to_path_buf(),
                source,
            })?;
        tmp.persist(&self.lockfile_path)
            .map_err(|err| PermissionHostError::Io {
                path: self.lockfile_path.clone(),
                source: err.error,
            })?;
        #[cfg(unix)]
        {
            let dir = fs::File::open(parent).map_err(|source| PermissionHostError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
            dir.sync_all().map_err(|source| PermissionHostError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        Ok(())
    }

    /// Records explicit operator approval for `plugin_id`'s entitlements and persists the lockfile.
    /// Rolls back the in-memory update if persisting to disk fails.
    pub fn approve_and_persist(
        &mut self,
        plugin_id: &str,
        artifact_digest: impl Into<String>,
        entitlements: &PermissionEntitlements,
    ) -> Result<PermissionLockEntry, PermissionHostError> {
        validate_plugin_id(plugin_id).map_err(|reason| {
            PermissionHostError::Compile(PermissionError::InvalidManifest {
                plugin_id: plugin_id.to_owned(),
                reason: reason.to_owned(),
            })
        })?;
        entitlements.validate(plugin_id).map_err(|reason| {
            PermissionHostError::Compile(PermissionError::InvalidManifest {
                plugin_id: plugin_id.to_owned(),
                reason,
            })
        })?;
        let entry = lock_entry_from_entitlements(plugin_id, artifact_digest.into(), entitlements);
        let previous = self
            .lockfile
            .plugins
            .insert(plugin_id.to_owned(), entry.clone());
        if let Err(err) = self.save() {
            if let Some(prev) = previous {
                self.lockfile.plugins.insert(plugin_id.to_owned(), prev);
            } else {
                self.lockfile.plugins.remove(plugin_id);
            }
            return Err(err);
        }
        Ok(entry)
    }

    /// Evaluates a plugin hot-reload against the persisted lockfile and `cordis.toml` policy.
    pub fn evaluate_hot_reload_upgrade(
        &self,
        plugin_id: &str,
        artifact_digest: impl Into<String>,
        entitlements: &PermissionEntitlements,
        container_dirs: ContainerDirs,
    ) -> Result<PermissionChecker, PermissionHostError> {
        self.evaluate_hot_reload_upgrade_with_baseline(
            plugin_id,
            artifact_digest,
            entitlements,
            container_dirs,
            None,
        )
    }

    /// Evaluates a plugin hot-reload against the persisted lockfile and optional baseline.
    pub fn evaluate_hot_reload_upgrade_with_baseline(
        &self,
        plugin_id: &str,
        artifact_digest: impl Into<String>,
        entitlements: &PermissionEntitlements,
        container_dirs: ContainerDirs,
        previous_baseline: Option<&PermissionLockEntry>,
    ) -> Result<PermissionChecker, PermissionHostError> {
        self.evaluate_hot_reload_upgrade_with_grant(
            plugin_id,
            artifact_digest,
            entitlements,
            container_dirs,
            previous_baseline,
            None,
        )
    }

    /// Evaluates a plugin hot-reload against the persisted lockfile, optional baseline lock entry,
    /// and optional previously compiled [`PermissionGrant`].
    pub fn evaluate_hot_reload_upgrade_with_grant(
        &self,
        plugin_id: &str,
        artifact_digest: impl Into<String>,
        entitlements: &PermissionEntitlements,
        container_dirs: ContainerDirs,
        previous_baseline: Option<&PermissionLockEntry>,
        previous_grant: Option<&PermissionGrant>,
    ) -> Result<PermissionChecker, PermissionHostError> {
        validate_plugin_id(plugin_id).map_err(|reason| {
            PermissionHostError::Compile(PermissionError::InvalidManifest {
                plugin_id: plugin_id.to_owned(),
                reason: reason.to_owned(),
            })
        })?;
        entitlements.validate(plugin_id).map_err(|reason| {
            PermissionHostError::Compile(PermissionError::InvalidManifest {
                plugin_id: plugin_id.to_owned(),
                reason,
            })
        })?;

        let requested =
            lock_entry_from_entitlements(plugin_id, artifact_digest.into(), entitlements);
        let existing_lock = self.lockfile.plugins.get(plugin_id);
        if let Some(entry) = existing_lock
            && !entry.plugin_id.is_empty()
            && entry.plugin_id != plugin_id
        {
            return Err(PermissionHostError::Compile(
                PermissionError::InvalidManifest {
                    plugin_id: plugin_id.to_owned(),
                    reason: format!(
                        "lockfile entry for plugin '{plugin_id}' has mismatched plugin_id '{}'",
                        entry.plugin_id
                    ),
                },
            ));
        }
        let has_lock_entry = existing_lock.is_some();
        let diff =
            cordis_permissions::diff_lock_entries(existing_lock.or(previous_baseline), &requested);
        if diff.requires_reapproval() {
            return Err(PermissionHostError::PrivilegeEscalationBlocked {
                plugin_id: plugin_id.to_owned(),
                diff: Box::new(diff),
            });
        }
        let policy = self.policy.effective_policy_for(plugin_id);
        let narrowed_lock = existing_lock.map(|existing| {
            let mut lock = requested.clone();
            if existing.allow_private_listen
                && !lock.allow_private_listen
                && lock
                    .approved_permissions
                    .iter()
                    .any(|p| p == "net:listen" || p.starts_with("net:listen:"))
            {
                lock.allow_private_listen = true;
            }
            lock
        });
        let grant = PermissionGrant::compile(
            plugin_id,
            entitlements,
            narrowed_lock.as_ref(),
            &policy,
            container_dirs,
        )?;
        if !has_lock_entry
            && let Some(prev) = previous_grant
        {
            let grant_diff = prev.diff_upgrade(&grant);
            if grant_diff.requires_reapproval() {
                return Err(PermissionHostError::PrivilegeEscalationBlocked {
                    plugin_id: plugin_id.to_owned(),
                    diff: Box::new(grant_diff),
                });
            }
        }
        Ok(PermissionChecker::new(grant))
    }

    /// Compiles a [`PermissionChecker`] for initial plugin activation using `cordis.toml` policy
    /// plus any persisted lockfile entry.
    pub fn compile_checker(
        &self,
        plugin_id: &str,
        entitlements: &PermissionEntitlements,
        container_dirs: ContainerDirs,
    ) -> Result<PermissionChecker, PermissionHostError> {
        let policy = self.policy.effective_policy_for(plugin_id);
        let lock_entry = self.lockfile.plugins.get(plugin_id);
        let grant = PermissionGrant::compile(
            plugin_id,
            entitlements,
            lock_entry,
            &policy,
            container_dirs,
        )?;
        Ok(PermissionChecker::new(grant))
    }

    /// Compiles an interned [`PluginAuthority`] via `interner` for zero-duplication host authority
    /// sharing across plugin instances.
    pub fn compile_authority(
        &self,
        interner: &Arc<PermissionPolicyInterner>,
        plugin_id: &str,
        entitlements: &PermissionEntitlements,
        container_dirs: ContainerDirs,
    ) -> Result<Arc<PluginAuthority>, PermissionHostError> {
        let effective = self.policy.effective_policy_for(plugin_id);
        let lock_entry = self.lockfile.plugins.get(plugin_id);
        let authority = interner.compile_authority(
            plugin_id,
            entitlements,
            lock_entry,
            &effective,
            container_dirs,
        )?;
        Ok(Arc::new(authority))
    }
}

/// Denies unsandboxed native dynamic library loading whenever the effective preset is
/// `PermissionPreset::Restricted` or `sys:native-load` / `sys.native-load` is explicitly denied.
pub(crate) fn ensure_native_load_allowed_parts<'a>(
    preset: PermissionPreset,
    denied_permissions: impl IntoIterator<Item = &'a str>,
    plugin_id: &str,
    resource: &Path,
) -> Result<(), PermissionHostError> {
    let explicitly_denied = denied_permissions
        .into_iter()
        .any(|d| cordis_permissions::normalize_permission_id_cow(d) == "sys:native-load");
    if preset == PermissionPreset::Restricted || explicitly_denied {
        let reason = if explicitly_denied {
            "native dynamic library loading is explicitly denied by `sys:native-load` policy"
        } else {
            "unsandboxed native dynamic libraries require Standard or Trusted permission preset"
        };
        return Err(PermissionHostError::Compile(PermissionError::Denied {
            plugin_id: plugin_id.to_owned(),
            permission: "sys:native-load".to_owned(),
            resource: resource.display().to_string(),
            reason: reason.to_owned(),
        }));
    }
    Ok(())
}

/// Denies unsandboxed native dynamic library loading whenever the effective policy is
/// `PermissionPreset::Restricted` or explicitly denies `sys:native-load` / `sys.native-load`.
pub(crate) fn ensure_native_load_allowed(
    policy: &PermissionPolicyConfig,
    plugin_id: &str,
    resource: &Path,
) -> Result<(), PermissionHostError> {
    ensure_native_load_allowed_parts(
        policy.preset,
        policy.deny.iter().map(String::as_str),
        plugin_id,
        resource,
    )
}

/// Unified native-load gate evaluating both `permission_store` and an attached
/// `PermissionChecker` independently (fail-closed: deny overrides allow).
pub(crate) fn ensure_native_load_allowed_for(
    permission_store: Option<&Arc<parking_lot::RwLock<HostPermissionStore>>>,
    checker: Option<&PermissionChecker>,
    effective_id: &str,
    resource: &Path,
) -> Result<(), PermissionHostError> {
    if let Some(store) = permission_store {
        let policy = store.read().effective_policy_for(effective_id);
        ensure_native_load_allowed(&policy, effective_id, resource)?;
    }
    if let Some(checker) = checker {
        let grant = checker.grant();
        ensure_native_load_allowed_parts(
            grant.preset(),
            grant.denied_permissions().iter().map(String::as_str),
            grant.plugin_id(),
            resource,
        )?;
    }
    Ok(())
}

/// Converts a plugin's declarative [`PermissionEntitlements`] into a [`PermissionLockEntry`].
pub use cordis_permissions::lock_entry_from_entitlements;

fn read_bounded_utf8_file_nofollow(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    let bytes = safe_fs::read_regular_file_bounded_nofollow(path, max_bytes).map_err(|err| {
        match err {
            cordis_bundle::SafeFsError::Io { source, .. } => source,
            other => std::io::Error::new(std::io::ErrorKind::InvalidInput, other.to_string()),
        }
    })?;
    String::from_utf8(bytes)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}
