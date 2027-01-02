//! Prepared-target composition for the fixed DSH standard Web profile.

#[cfg(feature = "v8")]
use crate::{
    V8ActorExecutor, V8CompatibilityDomainId, V8GuestConfig, V8PackageConfigSourceAdapter,
    V8PackageModulePlugin,
};
use anyhow::Context as _;
use cordis_core::{Plugin, PreparedPlugin};
use cordis_foreign::ForeignPlugin;
use cordis_loader::package_catalog::{PreparedTargetCatalog, PreparedTargetCatalogBuilder};
use cordis_loader::plan::{EntryId, InjectEntry, LoadPlan, LoadPlanBuilder, PluginEntry};
use cordis_loader::resolver::PluginRequest;
use cordis_package::{
    CatalogResolveError, PreparedTargetIdentity, Sha256Digest, TargetFailure, TargetPhase,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const DSH_REVISION: &str = "fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159";

/// One Loader row retained separately from its module and package identities.
#[derive(Clone, Debug)]
pub struct DshWebRow {
    order: usize,
    id: String,
    module: String,
    package: String,
    package_path: Option<PathBuf>,
    entrypoint: String,
    package_content_sha256: String,
    source: SourceProvenance,
    enablement: String,
    disabled: Value,
    config: Option<Value>,
    row_inject: Vec<String>,
    declared_inject: Vec<String>,
}

impl DshWebRow {
    /// Composition order from the official profile composer.
    pub fn order(&self) -> usize {
        self.order
    }
    /// Exact Loader row identity.
    pub fn id(&self) -> &str {
        &self.id
    }
    /// Exact module specifier selected by this row.
    pub fn module(&self) -> &str {
        &self.module
    }
    /// Exact owning package identity.
    pub fn package(&self) -> &str {
        &self.package
    }
    /// Package root of an occurrence accepted by catalog preflight.
    pub fn package_path(&self) -> Option<&Path> {
        self.package_path.as_deref()
    }
    /// Unchanged built entry path recorded in the host inventory.
    pub fn entrypoint(&self) -> &str {
        &self.entrypoint
    }
    /// Tracked package-content digest.
    pub fn package_content_sha256(&self) -> &str {
        &self.package_content_sha256
    }
    /// Patch that introduced this Loader row.
    pub fn introduced_by(&self) -> &str {
        &self.source.introduced_by
    }
    /// Last standard-composition patch that modified this row.
    pub fn last_modified_by(&self) -> &str {
        &self.source.last_modified_by
    }
    /// Preserved static enablement classification.
    pub fn enablement(&self) -> &str {
        &self.enablement
    }
    /// Original disabled value, including unevaluated conditional expressions.
    pub fn disabled(&self) -> &Value {
        &self.disabled
    }
    /// Original occurrence configuration.
    pub fn config(&self) -> Option<&Value> {
        self.config.as_ref()
    }
    /// Original Loader-row dependency overlay.
    pub fn row_inject(&self) -> &[String] {
        &self.row_inject
    }
    /// Dependency declaration discovered on the unchanged package component.
    pub fn declared_inject(&self) -> &[String] {
        &self.declared_inject
    }
}

use cordis_js_wire::ProfilePackageRoute;

/// Runtime coordinates recorded on each prepared catalog binding.
struct RuntimeCoordinates {
    actor: &'static str,
    adapter: &'static str,
    compatibility: &'static str,
    profile: &'static str,
}

/// An inventory row that passed shared package and entry-source preflight.
struct PackageTarget {
    #[cfg(feature = "v8")]
    root: PathBuf,
    #[cfg(feature = "v8")]
    subpath: String,
    #[cfg(all(feature = "bun-catalog", target_os = "linux"))]
    entrypoint: PathBuf,
    #[cfg(all(feature = "bun-catalog", target_os = "linux"))]
    declared_inject: Vec<String>,
    row: String,
    package: String,
}

trait DshRuntimeAdapter: Send + Sync + 'static {
    fn coordinates(&self) -> RuntimeCoordinates;

    fn prepare_occurrence(
        &self,
        target: &PackageTarget,
        config: Option<Value>,
        inject: &[String],
    ) -> Result<PreparedPlugin, TargetFailure>;
}

#[cfg(feature = "v8")]
struct V8DshAdapter {
    domain: V8CompatibilityDomainId,
    executor: Arc<V8ActorExecutor>,
    config_source_adapter: V8PackageConfigSourceAdapter,
    loader_base_url: String,
}

#[cfg(feature = "v8")]
impl DshRuntimeAdapter for V8DshAdapter {
    fn coordinates(&self) -> RuntimeCoordinates {
        RuntimeCoordinates {
            actor: "v8-actor",
            adapter: "cordis-js-v8@1",
            compatibility: "cordis@4.0.0-rc.13-exact",
            profile: "web-compat",
        }
    }

    fn prepare_occurrence(
        &self,
        target: &PackageTarget,
        config: Option<Value>,
        inject: &[String],
    ) -> Result<PreparedPlugin, TargetFailure> {
        let failure = |error: String| {
            TargetFailure::new(
                TargetPhase::OccurrencePrepare,
                format!("package `{}` row `{}`: {error}", target.package, target.row),
            )
            .expect("diagnostic")
        };
        let root_url =
            deno_core::ModuleSpecifier::from_directory_path(&target.root).map_err(|_| {
                failure(format!(
                    "package root is not an absolute file path: {}",
                    target.root.display()
                ))
            })?;
        let package = V8PackageModulePlugin::from_filesystem_package_subpath(
            root_url.to_string(),
            target.subpath.clone(),
        )
        .with_optional_config(config)
        .with_loader_occurrence(target.row.clone())
        .with_config_source_adapter(self.config_source_adapter.clone())
        .with_environment_base_url(self.loader_base_url.clone())
        .with_loader_inject(inject.to_vec());

        let base = ForeignPlugin::new(format!("dsh-web/{}", target.row), self.executor.clone());
        let definition = Plugin::prepare(
            &base,
            V8GuestConfig::package_module_plugin(self.domain.clone(), package),
        )
        .map_err(|error| failure(error.to_string()))?;
        let mut spec = definition.executor_definition().inject();
        for name in inject {
            spec = cordis_core::__internal::require_executor_local(
                spec,
                cordis_core::service::ServiceName::new(name.clone()),
                cordis_backend_v8::service_contract(),
            );
        }
        Ok(PreparedPlugin::from_input(
            base.with_inject(spec),
            definition,
        ))
    }
}

#[cfg(all(feature = "bun-catalog", target_os = "linux"))]
struct BunDshAdapter {
    package_dependencies: cordis_js_wire::BunPackageDependencies,
    config_source: Arc<Value>,
    executor: Arc<cordis_backend_bun::embedded_bun::WorkerExecutor>,
}

#[cfg(all(feature = "bun-catalog", target_os = "linux"))]
impl DshRuntimeAdapter for BunDshAdapter {
    fn coordinates(&self) -> RuntimeCoordinates {
        RuntimeCoordinates {
            actor: "bun-worker",
            adapter: "cordis-js-bun@1",
            compatibility: "cordis@4.0.0-rc.13-experimental",
            profile: "dsh-web-inventory",
        }
    }

    fn prepare_occurrence(
        &self,
        target: &PackageTarget,
        config: Option<Value>,
        inject: &[String],
    ) -> Result<PreparedPlugin, TargetFailure> {
        use cordis_backend_bun::embedded_bun::WorkerConfig;

        let mut spec = cordis_core::InjectSpec::none();
        let required = self
            .package_dependencies
            .get(&target.entrypoint)
            .and_then(Option::as_ref)
            .unwrap_or(&target.declared_inject);
        for name in required.iter().chain(inject) {
            spec = cordis_core::__internal::require_executor_local(
                spec,
                cordis_core::service::ServiceName::new(name.clone()),
                cordis_backend_bun::embedded_bun::service_contract(),
            );
        }
        let plugin = ForeignPlugin::new(format!("dsh-web/{}", target.row), self.executor.clone())
            .with_inject(spec);
        let definition = Plugin::prepare(
            &plugin,
            WorkerConfig {
                module: target.entrypoint.clone(),
                config,
                config_source: Some(self.config_source.clone()),
                loader_occurrence: Some(target.row.clone()),
            },
        )
        .map_err(|error| {
            TargetFailure::new(
                TargetPhase::OccurrencePrepare,
                format!("package `{}` row `{}`: {error}", target.package, target.row),
            )
            .expect("diagnostic")
        })?;
        Ok(PreparedPlugin::from_input(plugin, definition))
    }
}

/// Managed Loader plan, prepared target catalog, and DSH row bindings.
pub type DshManagedPlan = (
    LoadPlan,
    PreparedTargetCatalog,
    BTreeMap<String, (EntryId, PluginEntry)>,
);

/// Complete ordered standard composition and its existing Loader catalog.
pub struct DshWebComposition {
    rows: Vec<DshWebRow>,
    catalog: PreparedTargetCatalog,
    preparations: Vec<Result<PreparedPlugin, CatalogResolveError>>,
    modules: BTreeSet<String>,
    packages: BTreeMap<String, String>,
    inventory_sha256: String,
}

fn stream_regular_file_sha256(path: &Path, max_bytes: u64) -> anyhow::Result<Sha256Digest> {
    use sha2::Digest as _;
    let mut file = cordis_bundle::safe_fs::open_regular_file(
        path,
        cordis_bundle::safe_fs::SymlinkPolicy::Follow,
    )?;
    let len = file.metadata()?.len();
    anyhow::ensure!(
        len <= max_bytes,
        "entry source `{}` size {len} exceeds maximum {max_bytes} bytes",
        path.display()
    );
    let mut hasher = sha2::Sha256::new();
    let copied = std::io::copy(&mut file, &mut hasher)?;
    anyhow::ensure!(
        copied <= max_bytes,
        "entry source `{}` grew past maximum {max_bytes} bytes while hashing",
        path.display()
    );
    Ok(Sha256Digest::from_raw(hasher.finalize().into()))
}

impl DshWebComposition {
    /// Prepare every fixed inventory row through the Node package adapter and catalog seam.
    #[cfg(feature = "v8")]
    pub fn prepare(
        upstream: &Path,
        inventory: &[u8],
        domain: V8CompatibilityDomainId,
        executor: Arc<V8ActorExecutor>,
    ) -> anyhow::Result<Self> {
        let loader_module =
            deno_core::ModuleSpecifier::from_file_path(upstream.join("vendor/loader/lib/index.js"))
                .map_err(|_| {
                    anyhow::anyhow!("DSH Loader module path is not an absolute file path")
                })?;
        let home_paths_module = deno_core::ModuleSpecifier::from_file_path(
            upstream.join("packages/util/home-paths/lib/index.js"),
        )
        .map_err(|_| anyhow::anyhow!("DSH home-paths module is not an absolute file path"))?;
        let config_source_adapter = V8PackageConfigSourceAdapter::new(
            loader_module.to_string(),
            "interpolate",
            "expression",
            "__jsExpr",
        )
        .with_scope_binding("dshHomePath", home_paths_module.to_string(), "dshHomePath");
        let loader_base_url = deno_core::ModuleSpecifier::from_file_path(
            upstream.join("packages/bundle/web-app/package.json"),
        )
        .map_err(|_| anyhow::anyhow!("DSH Web bundle manifest is not an absolute path"))?
        .to_string();
        Self::prepare_with_runtime(
            upstream,
            inventory,
            &BTreeMap::new(),
            Arc::new(V8DshAdapter {
                domain,
                executor,
                config_source_adapter,
                loader_base_url,
            }),
        )
    }

    /// Prepare the fixed inventory for an established Bun Worker dispatcher.
    ///
    /// This prepares catalog bindings only. The caller is responsible for
    /// installing the Cordis facade and Loader services before admission.
    #[cfg(all(feature = "bun-catalog", target_os = "linux"))]
    pub fn prepare_bun(
        upstream: &Path,
        inventory: &[u8],
        executor: Arc<cordis_backend_bun::embedded_bun::WorkerExecutor>,
    ) -> anyhow::Result<Self> {
        Self::prepare_bun_with_dependencies(
            upstream,
            inventory,
            executor,
            Default::default(),
            &BTreeMap::new(),
        )
    }

    /// Inspect the actual components in the Bun Worker before Core admission.
    #[cfg(all(feature = "bun-catalog", target_os = "linux"))]
    pub async fn inspect_and_prepare_bun(
        upstream: &Path,
        inventory: &[u8],
        runtime: &crate::BunRuntime,
        disabled: &BTreeMap<String, bool>,
        profile: &Path,
    ) -> anyhow::Result<Self> {
        let declared = Self::prepare_bun(upstream, inventory, runtime.executor())?;
        let specifiers = declared
            .rows()
            .iter()
            .filter(|row| disabled.get(row.id()) == Some(&false))
            .map(DshWebRow::module)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let routes = runtime
            .resolve_profile_packages(profile, specifiers)
            .await?;
        let preflight = if routes.is_empty() {
            declared
        } else {
            Self::prepare_bun_with_dependencies(
                upstream,
                inventory,
                runtime.executor(),
                Default::default(),
                &routes,
            )?
        };
        let root = upstream.canonicalize()?;
        let mut paths = BTreeSet::new();
        for row in preflight
            .rows()
            .iter()
            .filter(|row| disabled.get(row.id()) == Some(&false))
        {
            let package = row
                .package_path()
                .ok_or_else(|| {
                    anyhow::anyhow!("Bun package preflight failed for row {}", row.id())
                })?
                .canonicalize()?;
            let entry = upstream.join(row.entrypoint());
            anyhow::ensure!(
                (routes.contains_key(row.module()) || package.starts_with(&root))
                    && entry.canonicalize()?.starts_with(&package),
                "Bun catalog entry for row {} is outside its prepared package",
                row.id()
            );
            paths.insert(entry);
        }
        let paths: Vec<_> = paths.into_iter().collect();
        drop(preflight);
        let dependencies = runtime.inspect_packages(&paths).await?;
        Self::prepare_bun_with_dependencies(
            upstream,
            inventory,
            runtime.executor(),
            dependencies,
            &routes,
        )
    }

    #[cfg(all(feature = "bun-catalog", target_os = "linux"))]
    fn prepare_bun_with_dependencies(
        upstream: &Path,
        inventory: &[u8],
        executor: Arc<cordis_backend_bun::embedded_bun::WorkerExecutor>,
        package_dependencies: cordis_js_wire::BunPackageDependencies,
        routes: &BTreeMap<String, ProfilePackageRoute>,
    ) -> anyhow::Result<Self> {
        let config_source = Arc::new(serde_json::json!({
            "module": upstream.join("vendor/loader/lib/index.js"),
            "base": upstream.join("packages/bundle/web-app/package.json"),
            "export": "interpolate",
            "sourceKey": "expression",
            "targetKey": "__jsExpr",
            "bindings": [{
                "name": "dshHomePath",
                "module": upstream.join("packages/util/home-paths/lib/index.js"),
                "export": "dshHomePath",
            }],
        }));
        Self::prepare_with_runtime(
            upstream,
            inventory,
            routes,
            Arc::new(BunDshAdapter {
                package_dependencies,
                executor,
                config_source,
            }),
        )
    }

    fn prepare_with_runtime(
        upstream: &Path,
        inventory: &[u8],
        routes: &BTreeMap<String, ProfilePackageRoute>,
        runtime: Arc<impl DshRuntimeAdapter>,
    ) -> anyhow::Result<Self> {
        let inventory: Inventory = serde_json::from_slice(inventory)?;
        anyhow::ensure!(
            inventory.schema_version == 1,
            "unsupported DSH inventory schema"
        );
        anyhow::ensure!(
            inventory.generated_from.revision == DSH_REVISION,
            "DSH inventory revision mismatch"
        );
        anyhow::ensure!(
            inventory.generated_from.profile == "web",
            "DSH inventory profile mismatch"
        );
        anyhow::ensure!(
            inventory.counts.entries == inventory.entries.len(),
            "DSH inventory row count mismatch"
        );

        let mut package_records = BTreeMap::new();
        for package in &inventory.packages {
            anyhow::ensure!(
                package_records
                    .insert(package.name.as_str(), package)
                    .is_none(),
                "duplicate DSH inventory package `{}`",
                package.name
            );
        }
        let coordinates = runtime.coordinates();
        let mut builder = PreparedTargetCatalogBuilder::new();
        let mut rows = Vec::with_capacity(inventory.entries.len());
        for entry in inventory.entries {
            anyhow::ensure!(
                !entry.host_export.subpath.trim().is_empty(),
                "DSH row `{}` has empty hostExport.subpath",
                entry.id
            );
            let row_inject = entry.row_inject.clone().unwrap_or_default();
            let declared_inject = match &entry.runtime.inject {
                Value::Array(entries) => entries
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
                Value::Object(entries) => entries.keys().cloned().collect(),
                Value::Null => Vec::new(),
                _ => anyhow::bail!("DSH row `{}` has invalid runtime inject metadata", entry.id),
            };
            anyhow::ensure!(
                entry.order == rows.len(),
                "DSH row order is not contiguous at `{}`",
                entry.id
            );
            let package = package_records.get(entry.package.as_str()).ok_or_else(|| {
                anyhow::anyhow!(
                    "DSH row `{}` names absent package `{}`",
                    entry.id,
                    entry.package
                )
            })?;
            anyhow::ensure!(
                package.tracked_content_sha256 == entry.package_content_sha256,
                "DSH row `{}` package content identity differs",
                entry.id
            );
            let route = routes.get(&entry.module);
            let package_root = route.map_or_else(
                || upstream.join(&entry.package_path),
                |route| route.root.clone(),
            );
            let entrypoint = route.map_or_else(
                || upstream.join(&entry.runtime.module_path),
                |route| route.entry.clone(),
            );
            let _ = &entrypoint;
            let mut artifact = Sha256Digest::parse_hex(&entry.package_content_sha256)?;
            let mut version = entry.package_version.clone();
            let (recorded_entrypoint, preparation): (String, Result<Sha256Digest, TargetFailure>) =
                if let Some(route) = route {
                    let pkg_dir = cordis_bundle::ConfinedDir::open_root(&package_root)
                        .with_context(|| {
                            format!(
                                "open confined profile package root `{}` for row `{}`",
                                package_root.display(),
                                entry.id
                            )
                        })?;
                    let rel_entry_path = route
                        .entry
                        .strip_prefix(&package_root)
                        .ok()
                        .or_else(|| {
                            cordis_permissions_contract::confined_path_strip_prefix(
                                &route.entry,
                                pkg_dir.root(),
                            )
                        })
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "Bun profile target for row {} is outside its selected package identity",
                                entry.id
                            )
                        })?;
                    let rel_entry_str = rel_entry_path.to_str().ok_or_else(|| {
                        anyhow::anyhow!(
                            "Bun profile target entrypoint for row {} is not valid UTF-8",
                            entry.id
                        )
                    })?;
                    let rel_entry =
                        cordis_bundle::SafeRelPath::parse(rel_entry_str).map_err(|err| {
                            anyhow::anyhow!(
                                "Bun profile target for row {} has unsafe relative entrypoint `{rel_entry_str}`: {err}",
                                entry.id
                            )
                        })?;
                    let manifest_rel =
                        cordis_bundle::SafeRelPath::parse_single_filename("package.json")
                            .expect("static manifest filename");
                    let manifest_bytes = pkg_dir
                        .read_file_bounded(
                            &manifest_rel,
                            cordis_js_wire::MAX_JS_MANIFEST_BYTES as u64,
                        )
                        .with_context(|| {
                            format!("read confined package.json for profile row `{}`", entry.id)
                        })?;
                    let parsed: Value = serde_json::from_slice(&manifest_bytes)?;
                    anyhow::ensure!(
                        parsed["name"].as_str() == Some(&entry.package),
                        "Bun profile target for row {} is outside its selected package identity",
                        entry.id
                    );
                    let entry_bytes = pkg_dir
                        .read_file_bounded(&rel_entry, cordis_js_wire::MAX_JS_FS_BYTES as u64)
                        .with_context(|| {
                            format!(
                                "read confined profile entrypoint `{rel_entry_str}` for row `{}`",
                                entry.id
                            )
                        })?;
                    version = parsed["version"].as_str().map(str::to_owned);
                    let manifest_hex = cordis_package::sha256_of(&manifest_bytes).to_hex();
                    let entry_digest = cordis_package::sha256_of(&entry_bytes);
                    // Profile packages have no pinned Git inventory. Bind the
                    // selected manifest and entry digests as the local input.
                    let local_identity =
                        format!("profile-entry-v1:{manifest_hex}:{}", entry_digest.to_hex());
                    artifact = cordis_package::sha256_of(local_identity.as_bytes());
                    let recorded = route
                        .entry
                        .to_str()
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "Bun profile target entrypoint for row {} is not valid UTF-8",
                                entry.id
                            )
                        })?
                        .to_owned();
                    (recorded, Ok(entry_digest))
                } else {
                    let expected_manifest = &package.manifest_sha256;
                    let check = (|| -> anyhow::Result<Sha256Digest> {
                        let manifest_bytes = cordis_bundle::safe_fs::read_regular_file_bounded(
                            &package_root.join("package.json"),
                            cordis_js_wire::MAX_JS_MANIFEST_BYTES as u64,
                            cordis_bundle::safe_fs::SymlinkPolicy::Follow,
                        )?;
                        let actual = cordis_package::sha256_of(&manifest_bytes).to_hex();
                        if actual != *expected_manifest {
                            anyhow::bail!(
                                "manifest hash mismatch: expected {expected_manifest}, found {actual}"
                            );
                        }
                        stream_regular_file_sha256(
                            &upstream.join(&entry.runtime.module_path),
                            cordis_js_wire::MAX_JS_FS_BYTES as u64,
                        )
                    })()
                    .map_err(|error| {
                        TargetFailure::new(
                            TargetPhase::PackageGraph,
                            format!("package `{}` row `{}`: {error}", entry.package, entry.id),
                        )
                        .expect("diagnostic")
                    });
                    (entry.runtime.module_path.clone(), check)
                };

            let verified_package = preparation.is_ok().then(|| package_root.clone());
            match preparation {
                Err(failure) => {
                    let identity = PreparedTargetIdentity::without_entry_source(
                        &entry.id,
                        &entry.package,
                        version.as_deref(),
                        artifact,
                        &recorded_entrypoint,
                        coordinates.actor,
                        coordinates.adapter,
                        coordinates.compatibility,
                        coordinates.profile,
                    )?;
                    builder.add_failed(identity, failure)?;
                }
                Ok(entry_digest) => {
                    let identity = PreparedTargetIdentity::new(
                        &entry.id,
                        &entry.package,
                        version.as_deref(),
                        artifact,
                        &recorded_entrypoint,
                        entry_digest,
                        coordinates.actor,
                        coordinates.adapter,
                        coordinates.compatibility,
                        coordinates.profile,
                    )?;
                    let target = PackageTarget {
                        #[cfg(feature = "v8")]
                        root: package_root,
                        #[cfg(feature = "v8")]
                        subpath: entry.host_export.subpath.clone(),
                        #[cfg(all(feature = "bun-catalog", target_os = "linux"))]
                        entrypoint: entrypoint.clone(),
                        #[cfg(all(feature = "bun-catalog", target_os = "linux"))]
                        declared_inject: declared_inject.clone(),
                        row: entry.id.clone(),
                        package: entry.package.clone(),
                    };
                    let runtime = runtime.clone();
                    let config_was_omitted = entry.config.is_none();
                    let expected_inject = row_inject.clone();
                    builder.add_ready(identity, move |request: PluginRequest<'_>| {
                        if request.inject().len() != expected_inject.len()
                            || request
                                .inject()
                                .iter()
                                .zip(&expected_inject)
                                .any(|(entry, expected)| {
                                    !matches!(entry, InjectEntry::Required(name) if name == expected)
                                })
                        {
                            return Err(TargetFailure::new(
                                TargetPhase::OccurrenceInject,
                                format!("package `{}` row `{}` does not match recorded Loader occurrence inject metadata", target.package, target.row),
                            ).expect("diagnostic"));
                        }
                        let requested_config = (!config_was_omitted || !request.config().is_null())
                            .then(|| request.config().clone());
                        runtime.prepare_occurrence(&target, requested_config, &expected_inject)
                    })?;
                }
            }
            rows.push(DshWebRow {
                order: entry.order,
                id: entry.id,
                module: entry.module,
                package: entry.package,
                package_path: verified_package,
                entrypoint: recorded_entrypoint,
                package_content_sha256: entry.package_content_sha256,
                source: entry.source,
                enablement: entry.enablement,
                disabled: entry.disabled,
                config: entry.config,
                row_inject,
                declared_inject,
            });
        }
        let catalog = builder.finish();
        let preparations = rows
            .iter()
            .map(|row| {
                let inject = row
                    .row_inject()
                    .iter()
                    .cloned()
                    .map(InjectEntry::Required)
                    .collect::<Vec<_>>();
                catalog
                    .prepare_optional_occurrence(row.id(), row.config(), &inject)
                    .map(|prepared| prepared.expect("every DSH row has an exact catalog binding"))
            })
            .collect();
        let modules = rows.iter().map(|row| row.module.clone()).collect();
        Ok(Self {
            rows,
            catalog,
            preparations,
            modules,
            packages: inventory
                .packages
                .into_iter()
                .map(|package| (package.name, package.tracked_content_sha256))
                .collect(),
            inventory_sha256: inventory.inventory_sha256,
        })
    }

    /// Verified installation package roots for the foreground metadata service.
    pub fn package_roots(&self) -> BTreeMap<&str, &Path> {
        self.rows
            .iter()
            .filter_map(|row| Some((row.package(), row.package_path()?)))
            .collect()
    }

    /// Ordered Loader rows, including disabled and conditional rows.
    pub fn rows(&self) -> &[DshWebRow] {
        &self.rows
    }
    /// Apply the pinned launcher's composed profile before building a managed plan.
    pub fn apply_profile_rows(&mut self, rows: &[Value]) -> anyhow::Result<()> {
        anyhow::ensure!(
            rows.len() == self.rows.len(),
            "Web profile row count differs from inventory"
        );
        for (row, configured) in self.rows.iter().zip(rows) {
            anyhow::ensure!(
                configured["id"].as_str() == Some(row.id())
                    && configured["name"].as_str() == Some(row.module()),
                "Web profile occurrence differs at {}",
                row.id()
            );
        }
        for (row, configured) in self.rows.iter_mut().zip(rows) {
            row.config = configured.get("config").cloned();
            row.disabled = configured
                .get("disabled")
                .cloned()
                .unwrap_or(Value::Bool(false));
        }
        Ok(())
    }

    /// Existing language-neutral catalog with one binding per row.
    pub fn catalog(&self) -> &PreparedTargetCatalog {
        &self.catalog
    }
    /// Successfully prepared Plugins in standard composition order.
    pub fn prepared_plugins(&self) -> impl Iterator<Item = &PreparedPlugin> {
        self.preparations
            .iter()
            .filter_map(|outcome| outcome.as_ref().ok())
    }
    /// Consume the fixed composition into its ordered rows and the exact
    /// occurrence preparations produced for those rows.
    pub fn into_ordered_occurrences(
        self,
    ) -> Vec<(DshWebRow, Result<PreparedPlugin, CatalogResolveError>)> {
        self.rows.into_iter().zip(self.preparations).collect()
    }

    /// Consume the fixed composition into one Loader-owned lifecycle plan.
    pub fn into_managed_plan(
        self,
        effective_disabled: &BTreeMap<String, bool>,
    ) -> anyhow::Result<DshManagedPlan> {
        let Self {
            rows,
            catalog,
            preparations,
            ..
        } = self;
        drop(preparations);
        let mut builder = LoadPlanBuilder::new();
        let mut ids = BTreeMap::new();
        for row in rows {
            let mut entry = PluginEntry::new(row.config.unwrap_or(Value::Null));
            entry.key = Some(row.id.clone());
            entry.name = Some(row.module);
            entry.disabled = *effective_disabled.get(&row.id).ok_or_else(|| {
                anyhow::anyhow!("Loader omitted disabled state for row `{}`", row.id)
            })?;
            entry.inject = row
                .row_inject
                .into_iter()
                .map(InjectEntry::Required)
                .collect();
            let id = builder.add_plugin(None, entry.clone())?;
            ids.insert(row.id, (id, entry));
        }
        Ok((builder.finish()?, catalog, ids))
    }
    /// Distinct module identities without collapsing Loader rows.
    pub fn module_identities(&self) -> impl Iterator<Item = &str> {
        self.modules.iter().map(String::as_str)
    }
    /// Distinct package identities without collapsing module identities.
    pub fn package_identities(&self) -> impl Iterator<Item = &str> {
        self.packages.keys().map(String::as_str)
    }
    /// Package-content digest for one exact package identity.
    pub fn package_content_sha256(&self, package: &str) -> Option<&str> {
        self.packages.get(package).map(String::as_str)
    }
    /// Canonical inventory receipt.
    pub fn inventory_sha256(&self) -> &str {
        &self.inventory_sha256
    }
    /// Failed rows paired with their exact preparation phase and terminal state.
    pub fn failures(&self) -> impl Iterator<Item = (&DshWebRow, &CatalogResolveError)> {
        self.rows
            .iter()
            .zip(&self.preparations)
            .filter_map(|(row, outcome)| outcome.as_ref().err().map(|failure| (row, failure)))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Inventory {
    schema_version: u64,
    generated_from: GeneratedFrom,
    counts: Counts,
    entries: Vec<Entry>,
    packages: Vec<Package>,
    inventory_sha256: String,
}
#[derive(Deserialize)]
struct GeneratedFrom {
    revision: String,
    profile: String,
}
#[derive(Deserialize)]
struct Counts {
    entries: usize,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Package {
    name: String,
    manifest_sha256: String,
    tracked_content_sha256: String,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SourceProvenance {
    introduced_by: String,
    last_modified_by: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Runtime {
    module_path: String,
    inject: Value,
}
#[derive(Deserialize)]
struct HostExport {
    subpath: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    order: usize,
    id: String,
    module: String,
    package: String,
    package_version: Option<String>,
    package_path: PathBuf,
    package_content_sha256: String,
    host_export: HostExport,
    runtime: Runtime,
    source: SourceProvenance,
    enablement: String,
    disabled: Value,
    #[serde(default)]
    config: Option<Value>,
    row_inject: Option<Vec<String>>,
}

#[cfg(all(test, feature = "v8"))]
mod tests {
    use super::*;
    #[cfg(not(miri))]
    use crate::test_harness as harness;
    use crate::{V8ActorTerminal, V8CompatibilityDomainOptions, V8EnvironmentProfile};
    use cordis_package::{TargetPhase, TargetTerminalState};

    const INVENTORY: &[u8] =
        include_bytes!("../../../docs/research/cordis-rs/dsh-web-inventory.json");

    struct StubAdapter;

    impl DshRuntimeAdapter for StubAdapter {
        fn coordinates(&self) -> RuntimeCoordinates {
            RuntimeCoordinates {
                actor: "stub-actor",
                adapter: "stub-adapter@1",
                compatibility: "stub",
                profile: "stub",
            }
        }

        fn prepare_occurrence(
            &self,
            target: &PackageTarget,
            _config: Option<Value>,
            _inject: &[String],
        ) -> Result<PreparedPlugin, TargetFailure> {
            Err(TargetFailure::new(
                TargetPhase::OccurrencePrepare,
                format!("stub rejected `{}` `{}`", target.package, target.row),
            )
            .expect("diagnostic"))
        }
    }

    #[test]
    fn empty_host_export_subpath_and_outside_symlink_profile_entrypoint_fail_closed() {
        let mut parsed: Value = serde_json::from_slice(INVENTORY).expect("parse inventory");
        parsed["entries"][0]["hostExport"]["subpath"] = Value::String("   ".to_owned());
        let empty_subpath = DshWebComposition::prepare_with_runtime(
            Path::new(env!("CARGO_MANIFEST_DIR")),
            &serde_json::to_vec(&parsed).expect("serialize inventory"),
            &BTreeMap::new(),
            Arc::new(StubAdapter),
        );
        let err = match empty_subpath {
            Ok(_) => panic!("empty hostExport.subpath must fail closed"),
            Err(err) => format!("{err:#}"),
        };
        assert!(err.contains("empty hostExport.subpath"), "{err}");

        // Exercise stream_regular_file_sha256 bounded reads and non-profile manifest hash mismatch.
        let hash_dir = std::env::temp_dir().join(format!(
            "cordis-dsh-web-hash-{:016x}",
            getrandom::u64().unwrap()
        ));
        std::fs::create_dir_all(&hash_dir).unwrap();
        let sample_file = hash_dir.join("entry.js");
        std::fs::write(&sample_file, b"export default 42;\n").unwrap();
        let digest = stream_regular_file_sha256(&sample_file, 64).expect("bounded sha256");
        assert_eq!(digest, cordis_package::sha256_of(b"export default 42;\n"));
        let oversize = stream_regular_file_sha256(&sample_file, 4).unwrap_err();
        assert!(
            oversize.to_string().contains("exceeds maximum"),
            "{oversize:#}"
        );

        let mut single_inv: Value = serde_json::from_slice(INVENTORY).expect("parse inventory");
        single_inv["entries"] = Value::Array(vec![single_inv["entries"][0].clone()]);
        single_inv["counts"]["entries"] = Value::from(1);
        let rel_pkg = single_inv["entries"][0]["runtime"]["packageDir"]
            .as_str()
            .unwrap_or("packages/plugin-manager")
            .to_owned();
        std::fs::create_dir_all(hash_dir.join(&rel_pkg)).unwrap();
        std::fs::write(
            hash_dir.join(&rel_pkg).join("package.json"),
            br#"{"name":"tampered","version":"0.0.0"}"#,
        )
        .unwrap();
        let mismatch_comp = DshWebComposition::prepare_with_runtime(
            &hash_dir,
            &serde_json::to_vec(&single_inv).unwrap(),
            &BTreeMap::new(),
            Arc::new(StubAdapter),
        )
        .expect("records failed target binding");
        assert_eq!(mismatch_comp.failures().count(), 1);
        let _ = std::fs::remove_dir_all(&hash_dir);

        #[cfg(unix)]
        {
            let unique = format!(
                "cordis-dsh-web-confined-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("clock")
                    .as_nanos()
            );
            let scratch = std::env::temp_dir().join(unique);
            let pkg_dir = scratch.join("pkg");
            let outside_file = scratch.join("outside.js");
            std::fs::create_dir_all(&pkg_dir).expect("create pkg dir");
            std::fs::write(&outside_file, b"export default {};\n").expect("write outside");
            let first_pkg = parsed["entries"][0]["package"]
                .as_str()
                .expect("package name")
                .to_owned();
            let first_mod = parsed["entries"][0]["module"]
                .as_str()
                .expect("module name")
                .to_owned();
            std::fs::write(
                pkg_dir.join("package.json"),
                serde_json::to_vec(&serde_json::json!({
                    "name": first_pkg,
                    "version": "1.0.0"
                }))
                .expect("manifest bytes"),
            )
            .expect("write package.json");
            let link_entry = pkg_dir.join("index.js");
            std::os::unix::fs::symlink(&outside_file, &link_entry).expect("create symlink");

            let mut valid_inventory: Value =
                serde_json::from_slice(INVENTORY).expect("parse inventory");
            valid_inventory["entries"] = Value::Array(vec![valid_inventory["entries"][0].clone()]);
            valid_inventory["counts"]["entries"] = Value::from(1);
            let mut routes = BTreeMap::new();
            routes.insert(
                first_mod.clone(),
                ProfilePackageRoute {
                    root: pkg_dir.clone(),
                    entry: link_entry.clone(),
                },
            );
            let outcome = DshWebComposition::prepare_with_runtime(
                &scratch,
                &serde_json::to_vec(&valid_inventory).expect("serialize 1-row inventory"),
                &routes,
                Arc::new(StubAdapter),
            );
            assert!(
                outcome.is_err(),
                "ConfinedDir must block symlink entrypoint escaping package root before read"
            );

            // Replace symlink with a valid confined regular file and exercise missing-root, outside-entry, missing-manifest, mismatched + matching profile package identity.
            std::fs::remove_file(&link_entry).expect("remove symlink");

            let mut missing_root_routes = BTreeMap::new();
            missing_root_routes.insert(
                first_mod.clone(),
                ProfilePackageRoute {
                    root: pkg_dir.join("nonexistent-root"),
                    entry: pkg_dir.join("nonexistent-root/index.js"),
                },
            );
            assert!(
                DshWebComposition::prepare_with_runtime(
                    &scratch,
                    &serde_json::to_vec(&valid_inventory).expect("serialize 1-row inventory"),
                    &missing_root_routes,
                    Arc::new(StubAdapter),
                )
                .is_err()
            );

            let mut outside_entry_routes = BTreeMap::new();
            outside_entry_routes.insert(
                first_mod.clone(),
                ProfilePackageRoute {
                    root: pkg_dir.clone(),
                    entry: outside_file.clone(),
                },
            );
            assert!(
                DshWebComposition::prepare_with_runtime(
                    &scratch,
                    &serde_json::to_vec(&valid_inventory).expect("serialize 1-row inventory"),
                    &outside_entry_routes,
                    Arc::new(StubAdapter),
                )
                .is_err()
            );

            std::fs::remove_file(pkg_dir.join("package.json")).expect("remove package.json");
            assert!(
                DshWebComposition::prepare_with_runtime(
                    &scratch,
                    &serde_json::to_vec(&valid_inventory).expect("serialize 1-row inventory"),
                    &routes,
                    Arc::new(StubAdapter),
                )
                .is_err()
            );

            std::fs::write(
                pkg_dir.join("package.json"),
                serde_json::to_vec(&serde_json::json!({
                    "name": first_pkg,
                    "version": "1.2.3"
                }))
                .expect("manifest bytes"),
            )
            .expect("write package.json before entrypoint exists");
            assert!(
                DshWebComposition::prepare_with_runtime(
                    &scratch,
                    &serde_json::to_vec(&valid_inventory).expect("serialize 1-row inventory"),
                    &routes,
                    Arc::new(StubAdapter),
                )
                .is_err()
            );

            std::fs::write(&link_entry, b"export default function () {}\n")
                .expect("write confined regular entrypoint");
            std::fs::write(
                pkg_dir.join("package.json"),
                serde_json::to_vec(&serde_json::json!({
                    "name": "wrong-package-identity",
                    "version": "1.2.3"
                }))
                .expect("manifest bytes"),
            )
            .expect("write mismatched package.json");
            let mismatch_id = DshWebComposition::prepare_with_runtime(
                &scratch,
                &serde_json::to_vec(&valid_inventory).expect("serialize 1-row inventory"),
                &routes,
                Arc::new(StubAdapter),
            );
            assert!(
                mismatch_id.is_err(),
                "mismatched profile package.json name must fail closed"
            );

            std::fs::write(
                pkg_dir.join("package.json"),
                serde_json::to_vec(&serde_json::json!({
                    "name": first_pkg,
                    "version": "1.2.3"
                }))
                .expect("manifest bytes"),
            )
            .expect("write matching package.json");
            let ok_comp = DshWebComposition::prepare_with_runtime(
                &scratch,
                &serde_json::to_vec(&valid_inventory).expect("serialize 1-row inventory"),
                &routes,
                Arc::new(StubAdapter),
            )
            .expect("valid confined profile package must prepare cleanly");
            assert_eq!(ok_comp.rows().len(), 1);
            let (_, stub_failure) = ok_comp
                .failures()
                .next()
                .expect("StubAdapter rejects at OccurrencePrepare after PackageGraph succeeds");
            assert_eq!(stub_failure.phase(), TargetPhase::OccurrencePrepare);
            let _ = std::fs::remove_dir_all(&scratch);
        }
    }

    crate::test_harness::cordis_test! {
        async fn failed_preparation_keeps_every_row_and_names_package_stage_and_terminal() {
            let domain = V8CompatibilityDomainId::new("acceptance/t062-failure").unwrap();
            let executor = Arc::new(
                V8ActorExecutor::start_compatibility_domain(
                    domain.clone(),
                    V8CompatibilityDomainOptions::default()
                        .with_environment(V8EnvironmentProfile::WebCompat),
                )
                .unwrap(),
            );
            let mut composition = DshWebComposition::prepare(
                Path::new(env!("CARGO_MANIFEST_DIR")),
                INVENTORY,
                domain,
                Arc::clone(&executor),
            )
            .unwrap();

            assert_eq!(composition.rows().len(), 200);
            assert_eq!(composition.catalog().bindings().len(), 200);
            let (row, failure) = composition.failures().next().unwrap();
            assert_eq!(row.id(), "tool-plugin-manager");
            assert_eq!(row.package(), "@deepseek-ai/dsh-plugin-manager");
            assert_eq!(failure.phase(), TargetPhase::PackageGraph);
            assert_eq!(failure.terminal_state(), TargetTerminalState::Failed);
            assert!(
                failure
                    .diagnostic()
                    .contains("package `@deepseek-ai/dsh-plugin-manager` row `tool-plugin-manager`")
            );

            let first = composition.rows()[0].clone();
            let mut profile: Vec<_> = composition
                .rows()
                .iter()
                .map(|row| serde_json::json!({ "id": row.id(), "name": row.module() }))
                .collect();
            profile[0]["config"] = serde_json::json!({"updated": true});
            profile[1]["id"] = Value::Null;
            assert!(composition.apply_profile_rows(&profile).is_err());
            assert_eq!(composition.rows()[0].config(), first.config());
            assert_eq!(composition.rows()[0].disabled(), first.disabled());

            drop(composition);
            executor.shutdown().await.unwrap();
            assert_eq!(executor.snapshot().live_domains(), 0);
        }
    }

    #[cfg(all(feature = "bun-catalog", target_os = "linux"))]
    crate::test_harness::cordis_test! {
        async fn bun_worker_loads_cordis_facade_with_isolated_async_contexts() {
            if !cordis_backend_bun::embedded_bun::is_linked() {
                return;
            }
            let domain = cordis_backend_bun::embedded_bun::Domain::start().unwrap();
            let script =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/test-bun-cordis-facade.mjs");
            domain.import(&script).await.unwrap();
            assert_eq!(
                domain.call_i32(c"verifyCordisBunFacade", 0).await.unwrap(),
                0,
            );
            domain.close().unwrap();
        }
    }

    #[cfg(all(feature = "bun-catalog", target_os = "linux"))]
    crate::test_harness::cordis_test! {
        async fn bun_facade_uses_real_core_fibers_and_services_across_restart() {
            use cordis_backend_bun::embedded_bun::WorkerConfig;

            let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts");
            if !cordis_backend_bun::embedded_bun::is_linked() {
                return;
            }
            let Some(upstream_os) = std::env::var_os("CORDIS_T062_DSH_ROOT") else {
                return;
            };
            let upstream = PathBuf::from(upstream_os);
            let runtime = crate::BunRuntime::start_with_controller(
                &scripts.join("test-bun-cordis-facade.mjs"),
                Some(&upstream),
            )
            .await
            .unwrap();
            assert_eq!(
                runtime
                    .domain()
                    .call_i32(c"verifyOfficialBunModules", 0)
                    .await
                    .unwrap(),
                0
            );
            let executor = runtime.executor();
            let root = cordis_core::Context::new();
            let name = "bun/core-fiber-fixture";
            let plugin = ForeignPlugin::new(name, executor.clone());
            let definition = plugin
                .prepare(WorkerConfig {
                    config_source: None,
                    loader_occurrence: None,
                    module: scripts.join("bun-cordis-fiber-fixture.mjs"),
                    config: Some(serde_json::json!({ "name": name })),
                })
                .unwrap();
            let fiber = root
                .spawn(PreparedPlugin::from_input(plugin, definition))
                .await
                .unwrap();
            assert_eq!(fiber.state(), cordis_core::FiberState::Active);
            assert_eq!(runtime.live_count(), 1);
            fiber.restart().await.unwrap();
            assert_eq!(fiber.state(), cordis_core::FiberState::Active);
            assert_eq!(runtime.live_count(), 1);
            let name = "bun/core-service-consumer";
            let consumer = ForeignPlugin::new(name, executor);
            let definition = consumer
                .prepare(WorkerConfig {
                    config_source: None,
                    loader_occurrence: None,
                    module: scripts.join("bun-cordis-fiber-fixture.mjs"),
                    config: Some(serde_json::json!({ "name": name, "consumer": true })),
                })
                .unwrap();
            let consumer = root
                .spawn(PreparedPlugin::from_input(consumer, definition))
                .await
                .unwrap();
            assert_eq!(runtime.live_count(), 2);
            consumer.dispose().await.unwrap();
            drop(consumer);
            fiber.dispose().await.unwrap();
            assert_eq!(runtime.live_count(), 0);
            let other_root = cordis_core::Context::new();
            let other_executor = runtime.executor();
            let other = ForeignPlugin::new("bun/other-runtime", other_executor);
            let definition = other
                .prepare(WorkerConfig {
                    config_source: None,
                    loader_occurrence: None,
                    module: scripts.join("bun-cordis-fiber-fixture.mjs"),
                    config: Some(serde_json::json!({ "name": "bun/other-runtime", "isolated": true })),
                })
                .unwrap();
            let other_fiber = other_root
                .spawn(PreparedPlugin::from_input(other, definition))
                .await
                .unwrap();
            other_fiber.dispose().await.unwrap();
            drop(other_fiber);
            drop(other_root);
            let web_executor = runtime.executor();
            let startup_name = "bun/web-startup-smoke";
            let startup = ForeignPlugin::new(startup_name, web_executor.clone());
            let startup_definition = startup
                .prepare(WorkerConfig {
                    config_source: None,
                    loader_occurrence: None,
                    module: scripts.join("bun-cordis-fiber-fixture.mjs"),
                    config: Some(serde_json::json!({
                        "name": startup_name,
                        "webStartup": { "host": "127.0.0.1", "port": 0 },
                    })),
                })
                .unwrap();
            let startup = root
                .spawn(PreparedPlugin::from_input(startup, startup_definition))
                .await
                .unwrap();
            let inventory = std::env::var_os("CORDIS_T062_VERIFIED_INVENTORY")
                .map(|path| std::fs::read(path).unwrap());
            let composition = DshWebComposition::prepare_bun(
                &upstream,
                inventory.as_deref().unwrap_or(INVENTORY),
                web_executor,
            )
            .unwrap();
            let disabled = composition
                .rows()
                .iter()
                .map(|row| (row.id().to_owned(), row.id() != "webserver"))
                .collect();
            let (plan, catalog, ids) = composition.into_managed_plan(&disabled).unwrap();
            let web = plan.load_managed(&root, &catalog).await;
            let entry = web.entry(&ids["webserver"].0).unwrap();
            assert_eq!(
                entry.state(),
                Some(cordis_core::FiberState::Active),
                "{:?}",
                web.startup()
                    .iter()
                    .find(|row| row.id() == &ids["webserver"].0)
                    .map(|row| row.state())
            );
            drop(entry);
            let port = u16::try_from(
                runtime
                    .domain()
                    .call_i32(c"officialBunWebPort", 0)
                    .await
                    .unwrap(),
            )
            .unwrap();
            let address = (std::net::Ipv4Addr::LOCALHOST, port);
            {
                use std::io::{Read, Write};
                let deadline = std::time::Duration::from_secs(3);
                let mut connection =
                    std::net::TcpStream::connect_timeout(&address.into(), deadline).unwrap();
                connection.set_read_timeout(Some(deadline)).unwrap();
                connection.write_all(b"GET /cordis-bun-smoke HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").unwrap();
                let mut response = String::new();
                connection.read_to_string(&mut response).unwrap();
                assert!(response.starts_with("HTTP/1.1 404 "), "{response}");
            }
            web.dispose().await.unwrap();
            assert_eq!(
                std::net::TcpStream::connect(address).unwrap_err().kind(),
                std::io::ErrorKind::ConnectionRefused,
            );
            eprintln!(
                "official WebServer managed row served HTTP 404 for an unregistered route and closed after Core disposal"
            );
            drop(web);
            drop(catalog);
            startup.dispose().await.unwrap();
            drop(startup);

            assert_eq!(runtime.live_count(), 0);
            drop(fiber);
            drop(root);
            runtime.close().await.unwrap();
        }
    }

    #[cfg(all(feature = "bun-catalog", target_os = "linux"))]
    crate::test_harness::cordis_test! {
        async fn bun_catalog_prepares_pinned_rows_and_preserves_v8_source_identities() {
            use cordis_backend_bun::embedded_bun::{Domain, WorkerExecutor, WorkerProjections};

            if !cordis_backend_bun::embedded_bun::is_linked() {
                return;
            }
            let Some(upstream_os) = std::env::var_os("CORDIS_T062_DSH_ROOT") else {
                return;
            };
            let upstream = PathBuf::from(upstream_os);
            let inventory = std::env::var_os("CORDIS_T062_VERIFIED_INVENTORY")
                .map(|path| std::fs::read(path).unwrap());
            let inventory = inventory.as_deref().unwrap_or(INVENTORY);
            let control = Arc::new(Domain::start().unwrap());
            let executor = Arc::new(WorkerExecutor::new(
                control.clone(),
                Arc::new(WorkerProjections::default()),
                c"activatePackage",
                c"retirePackage",
            ));
            let bun = DshWebComposition::prepare_bun(&upstream, inventory, executor).unwrap();
            assert_eq!(bun.prepared_plugins().count(), 200);
            let disabled = bun
                .rows
                .iter()
                .map(|row| (row.id.clone(), row.disabled.as_bool().unwrap_or(false)))
                .collect();
            let managed = bun.into_managed_plan(&disabled).unwrap();
            assert_eq!(managed.1.bindings().len(), 200);
            assert_eq!(managed.2.len(), 200);

            let runtime = V8CompatibilityDomainId::new("catalog/v8-baseline").unwrap();
            let v8_executor = Arc::new(
                V8ActorExecutor::start_compatibility_domain(
                    runtime.clone(),
                    V8CompatibilityDomainOptions::default()
                        .with_environment(V8EnvironmentProfile::WebCompat)
                        .with_host_modules(
                            [(
                                "@deepseek-ai/cordis".to_owned(),
                                "cordis:host".parse().unwrap(),
                            )]
                            .into_iter()
                            .collect(),
                        ),
                )
                .unwrap(),
            );
            let v8 =
                DshWebComposition::prepare(&upstream, inventory, runtime, v8_executor.clone()).unwrap();
            assert_eq!(v8.prepared_plugins().count(), 200);
            for (bun, v8) in managed.1.bindings().iter().zip(v8.catalog().bindings()) {
                let bun = bun.identity();
                let v8 = v8.identity();
                assert_eq!(bun.resolve_key(), v8.resolve_key());
                assert_eq!(bun.package_name(), v8.package_name());
                assert_eq!(bun.package_version(), v8.package_version());
                assert_eq!(bun.artifact_sha256(), v8.artifact_sha256());
                assert_eq!(bun.entrypoint(), v8.entrypoint());
                assert_eq!(bun.module_graph_sha256(), v8.module_graph_sha256());
                assert_eq!(bun.executor_id(), "bun-worker");
                assert_eq!(v8.executor_id(), "v8-actor");
            }
            drop(managed);
            Arc::try_unwrap(control).ok().unwrap().close().unwrap();
            drop(v8);
            v8_executor.shutdown().await.unwrap();
        }
    }

    crate::test_harness::cordis_test! {
        async fn complete_fixed_standard_composition_prepares_without_omission() {
            let Some(upstream_os) = std::env::var_os("CORDIS_T062_DSH_ROOT") else {
                return;
            };
            let upstream = PathBuf::from(upstream_os);
            let domain = V8CompatibilityDomainId::new("acceptance/t062-dsh-web").unwrap();
            let executor = Arc::new(
                V8ActorExecutor::start_compatibility_domain(
                    domain.clone(),
                    V8CompatibilityDomainOptions::default()
                        .with_environment(V8EnvironmentProfile::WebCompat)
                        .with_host_modules(
                            [(
                                "@deepseek-ai/cordis".to_owned(),
                                "cordis:host".parse().unwrap(),
                            )]
                            .into_iter()
                            .collect(),
                        ),
                )
                .unwrap(),
            );
            let inventory = std::env::var_os("CORDIS_T062_VERIFIED_INVENTORY")
                .map(|path| std::fs::read(path).expect("read verified inventory"));
            let inventory = inventory.as_deref().unwrap_or(INVENTORY);
            let expected_digest = match std::env::var("CORDIS_DSH_INVENTORY_AUTHORITY").as_deref() {
                Ok("fixed-path-v1") => {
                    "dc58d940cbc2ee104da33d4a8e1ddb9f76e43a91a75299e5ff5108237ecb7c88"
                }
                _ => "874367bbf4edf9224185a6b055403c942655311adefd63354532288ae5a950d1",
            };
            let composition =
                DshWebComposition::prepare(&upstream, inventory, domain, Arc::clone(&executor))
                    .unwrap();

            assert_eq!(composition.rows().len(), 200);
            assert_eq!(composition.catalog().bindings().len(), 200);
            assert_eq!(
                composition.prepared_plugins().count(),
                200,
                "{}",
                composition
                    .failures()
                    .map(|(row, failure)| format!("{}: {failure}", row.id()))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            assert!(
                composition
                    .catalog()
                    .prepare_occurrence(
                        "tool-plugin-manager",
                        &serde_json::json!({"not": "the recorded config"}),
                        &[],
                    )
                    .is_ok(),
                "Loader occurrence config is mutable input"
            );
            let controlled = match composition.catalog().prepare_occurrence(
                "tool-plugin-manager",
                &serde_json::json!({"not": "the recorded config"}),
                &[InjectEntry::Required("not-the-recorded-inject".to_owned())],
            ) {
                Err(failure) => failure,
                Ok(_) => panic!("mismatched occurrence inject must fail preflight"),
            };
            assert_eq!(controlled.phase(), TargetPhase::OccurrenceInject);
            assert_eq!(controlled.terminal_state(), TargetTerminalState::Failed);
            assert!(
                controlled
                    .diagnostic()
                    .contains("row `tool-plugin-manager`")
            );
            assert!(
                composition
                    .catalog()
                    .binding("tool-plugin-manager")
                    .unwrap()
                    .failure()
                    .is_none(),
                "occurrence evidence must not rewrite immutable target readiness"
            );
            assert_eq!(composition.module_identities().count(), 196);
            assert_eq!(composition.package_identities().count(), 193);
            let failures = composition
                .failures()
                .map(|(row, failure)| {
                    format!(
                        "package `{}` row `{}` phase={} terminal={}: {}",
                        row.package(),
                        row.id(),
                        failure.phase().as_str(),
                        failure.terminal_state().as_str(),
                        failure.diagnostic(),
                    )
                })
                .collect::<Vec<_>>();
            assert!(failures.is_empty(), "{}", failures.join("\n"));
            assert_eq!(composition.inventory_sha256(), expected_digest);
            assert_eq!(
                composition
                    .rows()
                    .iter()
                    .map(DshWebRow::order)
                    .collect::<Vec<_>>(),
                (0..200).collect::<Vec<_>>()
            );
            assert_eq!(
                composition
                    .rows()
                    .iter()
                    .map(DshWebRow::id)
                    .collect::<BTreeSet<_>>()
                    .len(),
                200
            );
            let first = &composition.rows()[0];
            assert_eq!(first.id(), "tool-plugin-manager");
            assert_eq!(first.enablement(), "disabled");
            assert_eq!(first.disabled(), &Value::Bool(true));
            assert_eq!(first.config(), None);
            assert!(first.row_inject().is_empty());
            assert_eq!(
                first.introduced_by(),
                "packages/bundle/base/cordis.patch.yml"
            );
            assert_eq!(
                first.last_modified_by(),
                "packages/bundle/base/cordis.patch.yml"
            );
            let connection = composition
                .rows()
                .iter()
                .find(|row| row.id() == "connection")
                .unwrap();
            assert_eq!(connection.row_inject(), ["webStartup"]);
            let missing_connection_inject = match composition.catalog().prepare_optional_occurrence(
                "connection",
                connection.config(),
                &[],
            ) {
                Err(failure) => failure,
                Ok(_) => panic!("connection must receive its recorded Loader inject metadata"),
            };
            assert_eq!(
                missing_connection_inject.phase(),
                TargetPhase::OccurrenceInject
            );
            assert_eq!(
                composition
                    .rows()
                    .iter()
                    .filter(|row| row.module() != row.package())
                    .count(),
                4
            );
            assert!(composition.rows().iter().all(|row| {
                row.package_content_sha256()
                    == composition.package_content_sha256(row.package()).unwrap()
            }));

            drop(composition);
            executor.shutdown().await.unwrap();
            let terminal = executor.snapshot();
            assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
            assert_eq!(terminal.live_domains(), 0);
            assert_eq!(terminal.live_instances(), 0);
            assert_eq!(terminal.live_context_handles(), 0);
            assert_eq!(terminal.live_generation_handles(), 0);
            assert_eq!(terminal.live_isolate_handles(), 0);
            assert_eq!(terminal.unjoined_actor_threads(), 0);
        }
    }
}
