//! Tiered JS execution routing (`QuickJsDefault` vs lazy singleton `V8CompatibilityDomain`).
//!
//! Under the default `< 100 MB` RSS profile, **zero** V8 workers or isolates are
//! started. Plugins execute in Tier 1 ([`JsExecutionTier::QuickJsDefault`])
//! unless they explicitly declare Node/`WebT059`/V8 compatibility, in which case
//! [`LazyV8DomainManager`] lazily mounts **at most one** shared
//! [`V8CompatibilityDomain`] per host process and reuses it across all
//! subsequent V8-tier plugins.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

/// Selected JS execution tier for a plugin artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum JsExecutionTier {
    /// Tier 1 (Default Low-Footprint): QuickJS-ng / lightweight embedded JS
    /// runtime with per-plugin byte memory limit and interrupt handler.
    #[default]
    QuickJsDefault,
    /// Tier 2 (On-Demand Node/`WebT059`/V8 Compatibility): lazily mounts at
    /// most one shared [`V8CompatibilityDomain`] per host process.
    V8Compatibility,
}

impl JsExecutionTier {
    /// Parses a tier string from config, bundle manifest, or directive comments.
    pub fn from_hint(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "quickjs" | "quickjs-ng" | "quickjs-default" | "default" | "tier1" | "low-footprint" => {
                Some(Self::QuickJsDefault)
            }
            "v8" | "v8-compatibility" | "v8-compat" | "node" | "nodejs" | "deno" | "webt059"
            | "web-t059" | "tier2" => Some(Self::V8Compatibility),
            _ => None,
        }
    }
}

/// Classifies whether a JS plugin artifact should run on Tier 1
/// ([`JsExecutionTier::QuickJsDefault`]) or lazily mount Tier 2
/// ([`JsExecutionTier::V8Compatibility`]).
///
/// Precedence:
/// 1. Explicit `config` fields (`js_tier`, `js_runtime`, `runtime`).
/// 2. Explicit bundle target/abi tuple (e.g. `target = "node"` / `"v8"` / `"js-v8"`,
///    or `abi` containing `v8`, `node`, or `t059`).
/// 3. `package.json` `cordis.runtime` / `cordis.tier` / `cordis.v8Compat` /
///    `cordis.webT059` declarations (when `path` is a package directory).
/// 4. Source header directives (`// @cordis-runtime v8`, `// @cordis-runtime node`,
///    `// @cordis-runtime web-t059`) or explicit `node:` built-in imports.
/// 5. Default: [`JsExecutionTier::QuickJsDefault`].
pub fn detect_js_execution_tier(
    path: &Path,
    config: &serde_json::Value,
    bundle_target_abi: Option<(&str, &str)>,
) -> JsExecutionTier {
    // 1. Explicit config override
    if let Some(obj) = config.as_object() {
        for key in ["js_tier", "js_runtime", "runtime", "tier"] {
            if let Some(hint) = obj.get(key).and_then(|v| v.as_str())
                && let Some(tier) = JsExecutionTier::from_hint(hint)
            {
                return tier;
            }
        }
        if obj
            .get("v8_compat")
            .or_else(|| obj.get("web_t059"))
            .and_then(|v| v.as_bool())
            == Some(true)
        {
            return JsExecutionTier::V8Compatibility;
        }
    }

    // 2. Bundle target / ABI declaration
    if let Some((target, abi)) = bundle_target_abi {
        let t = target.to_ascii_lowercase();
        let a = abi.to_ascii_lowercase();
        if t.contains("node")
            || t.contains("v8")
            || t.contains("t059")
            || a.contains("node")
            || a.contains("v8")
            || a.contains("t059")
        {
            return JsExecutionTier::V8Compatibility;
        }
    }

    // 3. `package.json` metadata when `path` is a package directory
    if path.is_dir() {
        let pkg_path = path.join("package.json");
        if let Ok(raw) = std::fs::read_to_string(&pkg_path)
            && let Ok(pkg) = serde_json::from_str::<serde_json::Value>(&raw)
            && let Some(tier) = inspect_package_json_tier(&pkg)
        {
            return tier;
        }
        // Inspect package entrypoint file if present
        if let Some(entry) = resolve_package_entry(path)
            && let Ok(source) = std::fs::read_to_string(&entry)
            && source_requires_v8_compat(&source)
        {
            return JsExecutionTier::V8Compatibility;
        }
        return JsExecutionTier::QuickJsDefault;
    }

    // 4. Single JS file directive / `node:` built-in import inspection
    if let Ok(source) = std::fs::read_to_string(path)
        && source_requires_v8_compat(&source)
    {
        return JsExecutionTier::V8Compatibility;
    }

    JsExecutionTier::QuickJsDefault
}

fn inspect_package_json_tier(pkg: &serde_json::Value) -> Option<JsExecutionTier> {
    if let Some(cordis) = pkg.get("cordis").and_then(|v| v.as_object()) {
        for key in ["runtime", "tier", "js_tier", "jsRuntime"] {
            if let Some(hint) = cordis.get(key).and_then(|v| v.as_str())
                && let Some(tier) = JsExecutionTier::from_hint(hint)
            {
                return Some(tier);
            }
        }
        if cordis
            .get("v8Compat")
            .or_else(|| cordis.get("v8_compat"))
            .or_else(|| cordis.get("webT059"))
            .or_else(|| cordis.get("web_t059"))
            .or_else(|| cordis.get("nodeCompat"))
            .and_then(|v| v.as_bool())
            == Some(true)
        {
            return Some(JsExecutionTier::V8Compatibility);
        }
    }
    None
}

/// Resolves the entrypoint `.js`/`.mjs`/`.cjs` file for a JS package directory.
pub fn resolve_package_entry(dir: &Path) -> Option<std::path::PathBuf> {
    let Ok(canon_dir) = std::fs::canonicalize(dir) else {
        return None;
    };
    let pkg_path = canon_dir.join("package.json");
    if let Ok(raw) = std::fs::read_to_string(&pkg_path)
        && let Ok(pkg) = serde_json::from_str::<serde_json::Value>(&raw)
        && let Some(main) = pkg.get("main").and_then(|v| v.as_str())
    {
        let main_rel = Path::new(main);
        let has_unsafe_component = main_rel.components().any(|c| {
            matches!(
                c,
                std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
                    | std::path::Component::ParentDir
            )
        });
        if !has_unsafe_component
            && let Ok(canon_candidate) = std::fs::canonicalize(canon_dir.join(main_rel))
            && canon_candidate.starts_with(&canon_dir)
            && canon_candidate.is_file()
        {
            return Some(canon_candidate);
        }
    }
    for default_name in ["index.mjs", "index.js", "index.cjs"] {
        if let Ok(canon_candidate) = std::fs::canonicalize(canon_dir.join(default_name))
            && canon_candidate.starts_with(&canon_dir)
            && canon_candidate.is_file()
        {
            return Some(canon_candidate);
        }
    }
    None
}

fn source_requires_v8_compat(source: &str) -> bool {
    for line in source.lines().take(64) {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("// @cordis-runtime") {
            if matches!(
                JsExecutionTier::from_hint(rest),
                Some(JsExecutionTier::V8Compatibility)
            ) {
                return true;
            }
        }
        if let Some(rest) = trimmed.strip_prefix("// @cordis-tier") {
            if matches!(
                JsExecutionTier::from_hint(rest),
                Some(JsExecutionTier::V8Compatibility)
            ) {
                return true;
            }
        }
        if trimmed.contains("from \"node:")
            || trimmed.contains("from 'node:")
            || trimmed.contains("require(\"node:")
            || trimmed.contains("require('node:")
        {
            return true;
        }
    }
    false
}

static NEXT_DOMAIN_ID: AtomicU64 = AtomicU64::new(1);

/// Shared singleton Tier 2 compatibility domain mounted lazily on first
/// explicit Node/`WebT059`/V8 plugin demand.
#[derive(Debug)]
pub struct V8CompatibilityDomain {
    domain_id: u64,
    mounted_plugins: RwLock<Vec<String>>,
}

impl V8CompatibilityDomain {
    fn new() -> Self {
        Self {
            domain_id: NEXT_DOMAIN_ID.fetch_add(1, Ordering::Relaxed),
            mounted_plugins: RwLock::new(Vec::new()),
        }
    }

    /// Unique monotonically assigned ID of this compatibility domain instance.
    pub fn domain_id(&self) -> u64 {
        self.domain_id
    }

    /// Records a plugin ID as hosted within this shared compatibility domain.
    pub fn register_plugin(&self, plugin_id: impl Into<String>) {
        let plugin_id = plugin_id.into();
        let mut guard = self.mounted_plugins.write();
        if !guard.iter().any(|existing| existing == &plugin_id) {
            guard.push(plugin_id);
        }
    }

    /// Removes a plugin ID when disposed from this compatibility domain.
    pub fn unregister_plugin(&self, plugin_id: &str) {
        self.mounted_plugins.write().retain(|id| id != plugin_id);
    }

    /// Returns a snapshot of plugin IDs currently mounted in this domain.
    pub fn mounted_plugins(&self) -> Vec<String> {
        self.mounted_plugins.read().clone()
    }

    /// Returns the count of plugins currently mounted in this shared domain.
    pub fn plugin_count(&self) -> usize {
        self.mounted_plugins.read().len()
    }
}

/// Optional callback invoked once when the singleton [`V8CompatibilityDomain`]
/// is lazily initialized (e.g. to boot a single shared V8/Deno worker thread).
pub type V8DomainInitHook = dyn Fn(&V8CompatibilityDomain) + Send + Sync;

/// Host-wide lazy singleton manager for Tier 2 [`V8CompatibilityDomain`].
///
/// Guarantees:
/// - **0** V8 domains/workers are started in the default profile.
/// - On first explicit Node/`WebT059`/V8-compat plugin demand, lazily mounts
///   **at most 1** shared [`V8CompatibilityDomain`].
/// - All subsequent V8-tier plugins reuse the exact same `Arc<V8CompatibilityDomain>`.
#[derive(Default)]
pub struct LazyV8DomainManager {
    domain: Mutex<Option<Arc<V8CompatibilityDomain>>>,
    mount_count: AtomicUsize,
    init_hook: RwLock<Option<Arc<V8DomainInitHook>>>,
}

impl std::fmt::Debug for LazyV8DomainManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LazyV8DomainManager")
            .field("is_mounted", &self.is_mounted())
            .field("mount_count", &self.mount_count())
            .finish()
    }
}

impl LazyV8DomainManager {
    /// Creates a dormant manager with **0** V8 domains started.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers an optional one-time initialization hook invoked only when
    /// the singleton [`V8CompatibilityDomain`] is lazily mounted.
    pub fn set_init_hook<F>(&self, hook: F)
    where
        F: Fn(&V8CompatibilityDomain) + Send + Sync + 'static,
    {
        *self.init_hook.write() = Some(Arc::new(hook));
    }

    /// Returns `true` if the singleton [`V8CompatibilityDomain`] has been
    /// lazily mounted.
    pub fn is_mounted(&self) -> bool {
        self.domain.lock().is_some()
    }

    /// Returns how many times a [`V8CompatibilityDomain`] was mounted
    /// (guaranteed `0` under default profile, and `1` after any number of
    /// V8-tier plugin loads).
    pub fn mount_count(&self) -> usize {
        self.mount_count.load(Ordering::Acquire)
    }

    /// Returns the currently mounted domain if one exists, without mounting one.
    pub fn current_domain(&self) -> Option<Arc<V8CompatibilityDomain>> {
        self.domain.lock().clone()
    }

    /// Lazily mounts the singleton [`V8CompatibilityDomain`] on first demand
    /// and registers `plugin_id` in it, returning the shared `Arc`.
    pub fn get_or_mount_domain(&self, plugin_id: impl Into<String>) -> Arc<V8CompatibilityDomain> {
        let plugin_id = plugin_id.into();
        let (domain, newly_mounted) = {
            let mut guard = self.domain.lock();
            if let Some(existing) = guard.as_ref() {
                (Arc::clone(existing), false)
            } else {
                let created = Arc::new(V8CompatibilityDomain::new());
                self.mount_count.fetch_add(1, Ordering::Release);
                *guard = Some(Arc::clone(&created));
                (created, true)
            }
        };

        if newly_mounted && let Some(hook) = self.init_hook.read().clone() {
            hook(&domain);
        }

        domain.register_plugin(plugin_id);
        domain
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_package_entry_contains_traversal_and_symlinks() {
        let base = std::env::temp_dir().join(format!(
            "cordis-r4-c1-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let pkg_dir = base.join("pkg");
        let src_dir = pkg_dir.join("src");
        std::fs::create_dir_all(&src_dir).expect("create temp dirs");

        let outside = base.join("outside.js");
        std::fs::write(&outside, "export default 1;").expect("write outside");

        // Reject `..` traversal in `main`.
        std::fs::write(pkg_dir.join("package.json"), r#"{"main":"../outside.js"}"#)
            .expect("write pkg");
        assert!(resolve_package_entry(&pkg_dir).is_none());

        // Reject absolute path in `main`.
        let abs_json = serde_json::json!({ "main": outside.to_string_lossy() }).to_string();
        std::fs::write(pkg_dir.join("package.json"), abs_json).expect("write abs pkg");
        assert!(resolve_package_entry(&pkg_dir).is_none());

        // Reject symlink escaping package directory.
        #[cfg(unix)]
        {
            let link_path = pkg_dir.join("escape.js");
            std::os::unix::fs::symlink(&outside, &link_path).expect("create symlink");
            std::fs::write(pkg_dir.join("package.json"), r#"{"main":"escape.js"}"#)
                .expect("write symlink pkg");
            assert!(resolve_package_entry(&pkg_dir).is_none());
            let _ = std::fs::remove_file(&link_path);
        }

        // Allow valid relative `main` inside the package directory.
        let valid_entry = src_dir.join("entry.js");
        std::fs::write(&valid_entry, "export default 42;").expect("write valid entry");
        std::fs::write(pkg_dir.join("package.json"), r#"{"main":"./src/entry.js"}"#)
            .expect("write valid pkg");
        let resolved = resolve_package_entry(&pkg_dir).expect("valid entry should resolve");
        assert_eq!(resolved, std::fs::canonicalize(&valid_entry).unwrap());

        let _ = std::fs::remove_dir_all(&base);
    }
}
