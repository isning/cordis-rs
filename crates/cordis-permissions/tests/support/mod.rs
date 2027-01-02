//! Shared `PolicyRig` builder for `cordis-permissions` 4-section table suites.

use cordis_permissions::{
    ContainerDirs, PermissionChecker, PermissionEntitlements, PermissionError, PermissionGrant,
    PermissionLockEntry, PermissionPolicyConfig, PermissionPreset,
};

/// Shared configuration rig assembled by table runners across all `cordis-permissions` suites.
#[derive(Clone, Debug)]
pub struct PolicyRig {
    pub plugin_id: String,
    pub entitlements: PermissionEntitlements,
    pub lock_entry: Option<PermissionLockEntry>,
    pub policy: PermissionPolicyConfig,
    pub container_dirs: Option<ContainerDirs>,
}

impl PolicyRig {
    pub fn new(preset: PermissionPreset) -> Self {
        Self {
            plugin_id: "org.example.probe".to_owned(),
            entitlements: PermissionEntitlements::default(),
            lock_entry: None,
            policy: PermissionPolicyConfig {
                preset,
                ..Default::default()
            },
            container_dirs: None,
        }
    }

    pub fn try_build_grant(&self) -> Result<PermissionGrant, PermissionError> {
        PermissionGrant::compile(
            &self.plugin_id,
            &self.entitlements,
            self.lock_entry.as_ref(),
            &self.policy,
            self.container_dirs.clone(),
        )
    }

    pub fn build_grant(&self) -> PermissionGrant {
        self.try_build_grant().expect("compile PermissionGrant")
    }

    pub fn build_checker(&self) -> PermissionChecker {
        PermissionChecker::new(self.build_grant())
    }
}
