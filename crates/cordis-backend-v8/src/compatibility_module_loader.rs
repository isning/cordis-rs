//! Per-isolate package graph admission and V8 module resolution.

use super::*;

#[derive(Clone, Default)]
pub(crate) struct AuthorizedHostWrappers {
    active: Rc<RefCell<HashSet<String>>>,
    registered: Rc<RefCell<HashSet<String>>>,
}

pub(crate) struct HostWrapperLease {
    registry: AuthorizedHostWrappers,
    specifier: String,
    inserted: bool,
}

impl AuthorizedHostWrappers {
    pub(crate) fn contains(&self, specifier: &str) -> bool {
        self.active.borrow().contains(specifier)
    }

    pub(crate) fn was_registered(&self, specifier: &str) -> bool {
        self.registered.borrow().contains(specifier)
    }

    pub(crate) fn register(&self, specifier: String) -> HostWrapperLease {
        let base = specifier
            .split(['?', '#'])
            .next()
            .unwrap_or(&specifier)
            .to_owned();
        self.registered.borrow_mut().insert(base);
        let inserted = self.active.borrow_mut().insert(specifier.clone());
        HostWrapperLease {
            registry: self.clone(),
            specifier,
            inserted,
        }
    }
}

impl Drop for HostWrapperLease {
    fn drop(&mut self) {
        if self.inserted {
            self.registry.active.borrow_mut().remove(&self.specifier);
        }
    }
}

#[derive(Default)]
pub(super) struct CompatibilityModuleLoader {
    pub(super) graphs: PackageGraphRegistry,
    pub(super) host_wrappers: AuthorizedHostWrappers,
    pub(super) node_t059: bool,
    #[cfg(feature = "node-compat")]
    pub(super) node_resolver: Option<Arc<node_host::Resolver>>,
    #[cfg(feature = "node-compat")]
    pub(super) cjs_support: Option<Arc<node_host::CjsSupport>>,
    pub(super) module_load_observer: Option<Arc<dyn V8ModuleLoadObserver>>,
    pub(super) host_modules: BTreeMap<String, ModuleSpecifier>,
    pub(super) permission_guard: Option<(
        Arc<cordis_permissions::PermissionChecker>,
        std::path::PathBuf,
    )>,
}

#[derive(Default)]
struct PackageGraphRegistryInner {
    active_graphs: HashMap<String, (PreparedPackageGraph, usize)>,
    logical_url_owners: HashMap<String, String>,
    referrer_to_graph: HashMap<String, String>,
    total_owners: usize,
}

/// Resolver data is local to its isolate. A lease keeps the graph installed
/// for exactly the lifetime of metadata evaluation or a guest instance.
#[derive(Clone, Default)]
pub(super) struct PackageGraphRegistry {
    inner: Rc<RefCell<PackageGraphRegistryInner>>,
    permission_guard: Option<(
        Arc<cordis_permissions::PermissionChecker>,
        std::path::PathBuf,
    )>,
}

pub(crate) struct PackageGraphLease {
    registry: PackageGraphRegistry,
    namespace: String,
}

impl PackageGraphRegistry {
    pub(super) fn confined(
        checker: Arc<cordis_permissions::PermissionChecker>,
        package_root: std::path::PathBuf,
    ) -> Self {
        Self {
            inner: Rc::new(RefCell::new(PackageGraphRegistryInner::default())),
            permission_guard: Some((checker, package_root)),
        }
    }

    pub(super) fn owner_count(&self) -> usize {
        self.inner.borrow().total_owners
    }

    pub(super) fn resolve(
        &self,
        specifier: &str,
        referrer: &str,
    ) -> Option<Result<ModuleSpecifier, PackageGraphError>> {
        let inner = self.inner.borrow();
        let ns = inner.referrer_to_graph.get(referrer)?;
        let (graph, _) = inner.active_graphs.get(ns)?;
        Some(graph.resolve(specifier, referrer))
    }

    pub(super) fn source(&self, url: &str) -> Option<Arc<[u8]>> {
        let inner = self.inner.borrow();
        let ns = inner.referrer_to_graph.get(url)?;
        let (graph, _) = inner.active_graphs.get(ns)?;
        graph.source(url)
    }

    pub(super) fn install(
        &self,
        graph: &PreparedPackageGraph,
    ) -> anyhow::Result<PackageGraphLease> {
        if let Some((checker, package_root)) = &self.permission_guard {
            graph.verify_confined(checker, package_root)?;
        }
        let mut inner = self.inner.borrow_mut();
        let ns = graph.namespace();
        let next_total = inner
            .total_owners
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("package graph total lease count overflow"))?;
        if let Some((_, owners)) = inner.active_graphs.get_mut(ns) {
            *owners = owners
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("package graph lease count overflow"))?;
            inner.total_owners = next_total;
            return Ok(PackageGraphLease {
                registry: self.clone(),
                namespace: ns.to_owned(),
            });
        }
        for (logical, source) in graph.logical_modules() {
            if let Some(owner_ns) = inner.logical_url_owners.get(logical)
                && let Some((existing, _)) = inner.active_graphs.get(owner_ns)
                && existing
                    .logical_modules()
                    .get(logical)
                    .is_some_and(|other| other.as_ref() != source.as_ref())
            {
                anyhow::bail!(
                    "prepared graph URL collision has mismatched immutable source: {logical}"
                );
            }
        }
        let ns_owned = ns.to_owned();
        for logical in graph.logical_modules().keys() {
            inner
                .logical_url_owners
                .entry(logical.clone())
                .or_insert_with(|| ns_owned.clone());
        }
        for module_url in graph.module_urls() {
            inner
                .referrer_to_graph
                .insert(module_url.to_owned(), ns_owned.clone());
        }
        for ext_url in graph.external_urls() {
            if graph.source(&ext_url).is_some() {
                inner.referrer_to_graph.insert(ext_url, ns_owned.clone());
            }
        }
        inner
            .active_graphs
            .insert(ns_owned.clone(), (graph.clone(), 1));
        inner.total_owners = next_total;
        Ok(PackageGraphLease {
            registry: self.clone(),
            namespace: ns_owned,
        })
    }
}

impl Drop for PackageGraphLease {
    fn drop(&mut self) {
        let mut inner = self.registry.inner.borrow_mut();
        inner.total_owners = inner
            .total_owners
            .checked_sub(1)
            .expect("a package graph lease owns one total count");
        let remove_graph = {
            let (_, owners) = inner
                .active_graphs
                .get_mut(&self.namespace)
                .expect("a package graph lease owns one registration");
            if *owners == 1 {
                true
            } else {
                *owners = owners
                    .checked_sub(1)
                    .expect("a package graph lease has positive owner count");
                false
            }
        };
        if remove_graph && let Some((graph, _)) = inner.active_graphs.remove(&self.namespace) {
            for module_url in graph.module_urls() {
                if inner.referrer_to_graph.get(module_url) == Some(&self.namespace) {
                    inner.referrer_to_graph.remove(module_url);
                }
            }
            for ext_url in graph.external_urls() {
                if inner.referrer_to_graph.get(&ext_url) == Some(&self.namespace) {
                    inner.referrer_to_graph.remove(&ext_url);
                }
            }
            for logical in graph.logical_modules().keys() {
                if inner.logical_url_owners.get(logical) == Some(&self.namespace) {
                    let replacement =
                        inner
                            .active_graphs
                            .iter()
                            .find_map(|(other_ns, (other_graph, _))| {
                                other_graph
                                    .logical_modules()
                                    .contains_key(logical)
                                    .then(|| other_ns.clone())
                            });
                    match replacement {
                        Some(other_ns) => {
                            inner.logical_url_owners.insert(logical.clone(), other_ns);
                        }
                        None => {
                            inner.logical_url_owners.remove(logical);
                        }
                    }
                }
            }
        }
    }
}

impl ModuleLoader for CompatibilityModuleLoader {
    fn resolve(
        &self,
        specifier: &str,
        referrer: &str,
        kind: ResolutionKind,
    ) -> Result<ModuleSpecifier, ModuleLoaderError> {
        let resolved = self.resolve_module(specifier, referrer, kind)?;
        if let Some(observer) = &self.module_load_observer {
            observer.on_resolve(referrer, specifier, resolved.as_str());
        }
        Ok(resolved)
    }

    fn load(
        &self,
        module_specifier: &ModuleSpecifier,
        maybe_referrer: Option<&ModuleLoadReferrer>,
        options: ModuleLoadOptions,
    ) -> ModuleLoadResponse {
        let response = self.load_module(module_specifier, maybe_referrer, options);
        if let Some(observer) = &self.module_load_observer {
            let observer = Arc::clone(observer);
            let url = module_specifier.clone();
            return match response {
                ModuleLoadResponse::Sync(result) => {
                    if result.is_ok() {
                        observer.on_load(&url);
                    }
                    ModuleLoadResponse::Sync(result)
                }
                ModuleLoadResponse::Async(future) => {
                    ModuleLoadResponse::Async(Box::pin(async move {
                        let source = future.await?;
                        observer.on_load(&url);
                        Ok(source)
                    }))
                }
            };
        }
        response
    }
}

fn read_confined_module_source(
    path: &std::path::Path,
    package_root: &std::path::Path,
) -> Result<String, ModuleLoaderError> {
    let pkg_dir = cordis_bundle::ConfinedDir::open_root(package_root).map_err(|err| match err {
        cordis_bundle::SafeFsError::Io { source, .. } => ModuleLoaderError::from_err(source),
        other => ModuleLoaderError::type_error(format!(
            "permission denied loading module \"{}\": {other}",
            path.display()
        )),
    })?;
    let canonical_target = std::fs::canonicalize(path).map_err(ModuleLoaderError::from_err)?;
    let Some(rel_path) =
        cordis_permissions::confined_path_strip_prefix(&canonical_target, pkg_dir.root())
    else {
        return Err(ModuleLoaderError::type_error(format!(
            "permission denied loading module \"{}\": escapes package root",
            path.display()
        )));
    };
    let Some(raw_rel) = rel_path.to_str() else {
        return Err(ModuleLoaderError::type_error(format!(
            "permission denied loading module \"{}\": non-UTF-8 path",
            path.display()
        )));
    };
    let rel_norm = raw_rel.replace('\\', "/");
    let rel = cordis_bundle::SafeRelPath::parse(&rel_norm).map_err(|err| {
        ModuleLoaderError::type_error(format!(
            "permission denied loading module \"{}\": {err}",
            path.display()
        ))
    })?;
    let bytes = pkg_dir
        .read_file_bounded(&rel, crate::MAX_JS_FS_BYTES as u64)
        .map_err(|err| match err {
            cordis_bundle::SafeFsError::TooLarge { max_bytes, .. } => {
                ModuleLoaderError::type_error(format!(
                    "permission denied loading module \"{}\": exceeds size limit of {max_bytes} bytes",
                    path.display()
                ))
            }
            cordis_bundle::SafeFsError::NotRegularFile { .. } => ModuleLoaderError::type_error(
                format!(
                    "permission denied loading module \"{}\": target is not a regular file",
                    path.display()
                ),
            ),
            cordis_bundle::SafeFsError::SymlinkOrEscape { detail, .. } => {
                ModuleLoaderError::type_error(format!(
                    "permission denied loading module \"{}\": {detail}",
                    path.display()
                ))
            }
            cordis_bundle::SafeFsError::Io { source, .. } => ModuleLoaderError::from_err(source),
            other => ModuleLoaderError::type_error(format!(
                "permission denied loading module \"{}\": {other}",
                path.display()
            )),
        })?;
    String::from_utf8(bytes).map_err(|err| {
        ModuleLoaderError::type_error(format!(
            "permission denied loading module \"{}\": invalid UTF-8 ({err})",
            path.display()
        ))
    })
}

impl CompatibilityModuleLoader {
    fn check_internal_module_access(
        &self,
        resolved: &ModuleSpecifier,
        referrer: Option<&str>,
    ) -> Result<(), ModuleLoaderError> {
        let canonical = resolved.as_str();
        let base = canonical.split(['?', '#']).next().unwrap_or(canonical);
        let referrer_base = referrer.map(|r| r.split(['?', '#']).next().unwrap_or(r));
        if base == DSH_PACKAGE_SERVICE_SPECIFIER {
            let allowed_referrer = self.permission_guard.is_none()
                && referrer_base
                    .is_some_and(|r| r.starts_with("file:///cordis-v8-loader-catalog-provider-"));
            if !allowed_referrer {
                return Err(ModuleLoaderError::type_error(
                    "internal DSH package service module",
                ));
            }
            return Ok(());
        }
        if self.permission_guard.is_some() {
            let is_top_level_host_preload =
                matches!(referrer_base, None | Some("" | "." | "-no-referrer-"))
                    && self.host_wrappers.contains(base);
            if resolved.scheme() == "ext" || base == INTERNAL_BRIDGE_SPECIFIER {
                let allowed_referrer =
                    matches!(referrer_base, Some(HOST_SPECIFIER | LOADER_SPECIFIER))
                        || referrer_base.is_some_and(|r| {
                            r.starts_with("ext:") || self.host_wrappers.contains(r)
                        })
                        || (base == INTERNAL_BRIDGE_SPECIFIER && is_top_level_host_preload);
                if !allowed_referrer {
                    return Err(ModuleLoaderError::type_error(format!(
                        "internal Cordis runtime module '{canonical}' cannot be imported directly in confined mode"
                    )));
                }
                return Ok(());
            }
            match base {
                HOST_SPECIFIER | PORTABLE_SPECIFIER => {
                    let allowed_referrer =
                        matches!(referrer_base, Some(PUBLIC_SPECIFIER | PORTABLE_SPECIFIER))
                            || referrer_base.is_some_and(|r| self.host_wrappers.contains(r));
                    if !allowed_referrer {
                        return Err(ModuleLoaderError::type_error(format!(
                            "internal Cordis runtime module '{canonical}' cannot be imported directly in confined mode"
                        )));
                    }
                }
                LOADER_SPECIFIER => {
                    return Err(ModuleLoaderError::type_error(format!(
                        "internal Cordis runtime module '{canonical}' cannot be imported directly in confined mode"
                    )));
                }
                _ if self.host_wrappers.was_registered(base)
                    || base.starts_with("file:///cordis-v8-") =>
                {
                    let allowed_referrer = referrer_base
                        .is_some_and(|r| self.host_wrappers.contains(r))
                        || is_top_level_host_preload;
                    if !allowed_referrer {
                        return Err(ModuleLoaderError::type_error(format!(
                            "internal Cordis host wrapper module '{canonical}' cannot be imported directly in confined mode"
                        )));
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn is_builtin_virtual_module(resolved: &ModuleSpecifier) -> bool {
        resolved.scheme() == "ext"
            || matches!(
                resolved.as_str(),
                DSH_PACKAGE_SERVICE_SPECIFIER
                    | INTERNAL_BRIDGE_SPECIFIER
                    | PUBLIC_SPECIFIER
                    | PORTABLE_SPECIFIER
                    | HOST_SPECIFIER
                    | LOADER_SPECIFIER
            )
    }

    fn check_permission_guard(
        &self,
        module_specifier: &ModuleSpecifier,
    ) -> Result<(), ModuleLoaderError> {
        let Some((checker, package_root)) = &self.permission_guard else {
            return Ok(());
        };
        if Self::is_builtin_virtual_module(module_specifier)
            || self.host_wrappers.contains(module_specifier.as_str())
        {
            return Ok(());
        }
        let check_result = if module_specifier.scheme() == "file" {
            if module_specifier
                .host_str()
                .is_some_and(|host| !host.is_empty() && !host.eq_ignore_ascii_case("localhost"))
            {
                Err(cordis_permissions::PermissionError::Denied {
                    plugin_id: checker.grant().plugin_id().to_owned(),
                    permission: "js:module-import".to_owned(),
                    resource: module_specifier.as_str().to_owned(),
                    reason: "remote file:// module URLs are not permitted".to_owned(),
                })
            } else {
                match module_specifier.to_file_path() {
                    Ok(decoded_path) => checker.check_module_path(&decoded_path, package_root),
                    Err(()) => Err(cordis_permissions::PermissionError::Denied {
                        plugin_id: checker.grant().plugin_id().to_owned(),
                        permission: "js:module-import".to_owned(),
                        resource: module_specifier.as_str().to_owned(),
                        reason: "malformed file:// module URL".to_owned(),
                    }),
                }
            }
        } else {
            checker.check_module_import(module_specifier.as_str(), package_root)
        };
        if let Err(err) = check_result {
            return Err(ModuleLoaderError::type_error(format!(
                "permission denied loading module \"{}\": {err}",
                module_specifier.as_str()
            )));
        }
        Ok(())
    }

    fn resolve_module(
        &self,
        specifier: &str,
        referrer: &str,
        _kind: ResolutionKind,
    ) -> Result<ModuleSpecifier, ModuleLoaderError> {
        let resolved = self.resolve_module_inner(specifier, referrer)?;
        // Enforce internal-module restrictions on the canonical normalized ModuleSpecifier
        // so uppercase/mixed-case scheme variants (e.g. `CORDIS:host`) cannot bypass guards.
        self.check_internal_module_access(&resolved, Some(referrer))?;
        // Enforce package-root confinement at resolution time too so cached ModuleMap
        // entries cannot be re-imported by untrusted guest code via dynamic `import()`.
        self.check_permission_guard(&resolved)?;
        Ok(resolved)
    }

    fn resolve_module_inner(
        &self,
        specifier: &str,
        referrer: &str,
    ) -> Result<ModuleSpecifier, ModuleLoaderError> {
        if self.node_t059 && specifier.starts_with("node:") {
            return ModuleSpecifier::parse(specifier).map_err(ModuleLoaderError::from_err);
        }
        if !self.node_t059
            && let Some(result) = self.graphs.resolve(specifier, referrer)
        {
            let resolved =
                result.map_err(|error| ModuleLoaderError::type_error(error.to_string()))?;
            if self.permission_guard.is_some()
                && resolved.as_str() == HOST_SPECIFIER
                && matches!(specifier, "cordis" | "@deepseek-ai/cordis")
            {
                return ModuleSpecifier::parse(PUBLIC_SPECIFIER)
                    .map_err(ModuleLoaderError::from_err);
            }
            return Ok(resolved);
        }
        if specifier == INTERNAL_BRIDGE_SPECIFIER {
            return ModuleSpecifier::parse(INTERNAL_BRIDGE_SPECIFIER)
                .map_err(ModuleLoaderError::from_err);
        }
        if specifier == "cordis" {
            return ModuleSpecifier::parse(PUBLIC_SPECIFIER).map_err(ModuleLoaderError::from_err);
        }
        if specifier == "@cordisjs/loader" {
            return ModuleSpecifier::parse(LOADER_SPECIFIER).map_err(ModuleLoaderError::from_err);
        }
        if let Some(module) = self.host_modules.get(specifier) {
            return Ok(module.clone());
        }
        #[cfg(feature = "node-compat")]
        if let Some(resolver) = &self.node_resolver
            && referrer.starts_with("file:")
        {
            let referrer = ModuleSpecifier::parse(referrer).map_err(ModuleLoaderError::from_err)?;
            return resolver
                .resolve(
                    specifier,
                    &referrer,
                    node_resolver::ResolutionMode::Import,
                    node_resolver::NodeResolutionKind::Execution,
                )
                .map_err(ModuleLoaderError::from_err)?
                .into_url()
                .map_err(ModuleLoaderError::from_err);
        }
        if specifier.starts_with("node:") {
            return Err(ModuleLoaderError::type_error(format!(
                "environment profile \"{MINIMAL_ENVIRONMENT_PROFILE}\" does not provide module \"{specifier}\""
            )));
        }
        resolve_import(specifier, referrer).map_err(ModuleLoaderError::from_err)
    }

    fn load_module(
        &self,
        module_specifier: &ModuleSpecifier,
        maybe_referrer: Option<&ModuleLoadReferrer>,
        options: ModuleLoadOptions,
    ) -> ModuleLoadResponse {
        let referrer_str = maybe_referrer.map(|r| r.specifier.as_str());
        if let Err(err) = self.check_internal_module_access(module_specifier, referrer_str) {
            return ModuleLoadResponse::Sync(Err(err));
        }
        if !self.node_t059
            && let Some(source) = self.graphs.source(module_specifier.as_str())
        {
            if let Err(err) = self.check_permission_guard(module_specifier) {
                return ModuleLoadResponse::Sync(Err(err));
            }
            return ModuleLoadResponse::Sync(Ok(ModuleSource::new(
                ModuleType::JavaScript,
                ModuleSourceCode::Bytes(source.into()),
                module_specifier,
                None,
            )));
        }
        if let Some(source) = match module_specifier.as_str() {
            DSH_PACKAGE_SERVICE_SPECIFIER => Some(cordis_js_wire::DSH_PACKAGE_SERVICE_MJS),
            INTERNAL_BRIDGE_SPECIFIER => Some(INTERNAL_BRIDGE_SOURCE),
            PUBLIC_SPECIFIER => Some(PUBLIC_SOURCE),
            PORTABLE_SPECIFIER => Some(PORTABLE_SOURCE),
            LOADER_SPECIFIER => Some(LOADER_SOURCE),
            _ => None,
        } {
            return ModuleLoadResponse::Sync(Ok(ModuleSource::new(
                ModuleType::JavaScript,
                ModuleSourceCode::String(deno_core::FastString::from_static(source)),
                module_specifier,
                None,
            )));
        }
        if module_specifier.as_str() == HOST_SPECIFIER {
            return ModuleLoadResponse::Sync(Ok(ModuleSource::new(
                ModuleType::JavaScript,
                ModuleSourceCode::String(host_source().into_owned().into()),
                module_specifier,
                None,
            )));
        }
        if let Err(err) = self.check_permission_guard(module_specifier) {
            return ModuleLoadResponse::Sync(Err(err));
        }
        #[cfg(feature = "node-compat")]
        if let Some(cjs) = &self.cjs_support
            && module_specifier.scheme() == "file"
        {
            match cjs.is_cjs(module_specifier) {
                Ok(true) => {
                    let specifier = module_specifier.clone();
                    let cjs = cjs.clone();
                    let confined_root =
                        self.permission_guard.as_ref().map(|(_, root)| root.clone());
                    return ModuleLoadResponse::Async(Box::pin(async move {
                        let path = specifier
                            .to_file_path()
                            .map_err(|_| ModuleLoaderError::type_error("invalid file URL"))?;
                        let source = if let Some(package_root) = confined_root {
                            read_confined_module_source(&path, &package_root)?
                        } else {
                            cordis_bundle::safe_fs::read_regular_file_utf8_bounded(
                                &path,
                                crate::MAX_JS_FS_BYTES as u64,
                                cordis_bundle::safe_fs::SymlinkPolicy::Follow,
                            )
                            .map_err(|err| ModuleLoaderError::generic(err.to_string()))?
                        };
                        let translated = cjs
                            .translate(&specifier, source)
                            .await
                            .map_err(ModuleLoaderError::from_err)?;
                        Ok(ModuleSource::new(
                            ModuleType::JavaScript,
                            ModuleSourceCode::String(translated.into()),
                            &specifier,
                            None,
                        ))
                    }));
                }
                Ok(false) => {}
                Err(error) => {
                    return ModuleLoadResponse::Sync(Err(ModuleLoaderError::from_err(error)));
                }
            }
        }
        if let Some((_, package_root)) = &self.permission_guard
            && module_specifier.scheme() == "file"
        {
            let module_type = match options.requested_module_type {
                deno_core::RequestedModuleType::None => ModuleType::JavaScript,
                deno_core::RequestedModuleType::Json => ModuleType::Json,
                _ => {
                    return ModuleLoadResponse::Sync(Err(ModuleLoaderError::type_error(format!(
                        "unsupported module type loading confined module \"{}\"",
                        module_specifier.as_str()
                    ))));
                }
            };
            let path = match module_specifier.to_file_path() {
                Ok(path) => path,
                Err(()) => {
                    return ModuleLoadResponse::Sync(Err(ModuleLoaderError::type_error(
                        "invalid file URL",
                    )));
                }
            };
            return match read_confined_module_source(&path, package_root) {
                Ok(source) => ModuleLoadResponse::Sync(Ok(ModuleSource::new(
                    module_type,
                    ModuleSourceCode::String(source.into()),
                    module_specifier,
                    None,
                ))),
                Err(err) => ModuleLoadResponse::Sync(Err(err)),
            };
        }
        FsModuleLoader.load(module_specifier, maybe_referrer, options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v8_host::package_graph::{HostExternal, PackageInput, PreparedPackageGraph};

    #[test]
    fn host_wrapper_lease_and_package_graph_registry_multi_owner_handoff_preserve_invariants() {
        #[cfg(not(miri))]
        let _fd_guard = crate::test_harness::FdLeakGuard::capture("sync_fd_test");
        let wrappers = AuthorizedHostWrappers::default();
        let spec = "cordis:host-wrapper/pkg?v=1#frag".to_owned();
        assert!(!wrappers.contains(&spec));
        assert!(!wrappers.was_registered("cordis:host-wrapper/pkg"));
        {
            let _lease = wrappers.register(spec.clone());
            assert!(wrappers.contains(&spec));
            assert!(wrappers.was_registered("cordis:host-wrapper/pkg"));
        }
        assert!(!wrappers.contains(&spec));
        assert!(wrappers.was_registered("cordis:host-wrapper/pkg"));

        let scratch = std::env::temp_dir().join(format!(
            "cordis-compat-loader-test-{:016x}",
            getrandom::u64().unwrap()
        ));
        let pkg_dir = scratch.join("app");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(
            pkg_dir.join("package.json"),
            br#"{"name":"@fixture/shared-app","version":"1.0.0","type":"module","exports":"./index.js"}"#,
        )
        .unwrap();
        std::fs::write(
            pkg_dir.join("index.js"),
            b"import { x } from '@fixture/ext';\nexport default x;\n",
        )
        .unwrap();
        let url = ModuleSpecifier::from_directory_path(&pkg_dir).unwrap();
        let input = PackageInput::new(&pkg_dir, url);

        let g1 = PreparedPackageGraph::prepare(
            "@fixture/shared-app",
            [input.clone()],
            [(
                "@fixture/ext".to_owned(),
                HostExternal::Source(Arc::from(b"export const x = 1;\n".as_slice())),
            )],
        )
        .unwrap();
        let g2 = PreparedPackageGraph::prepare(
            "@fixture/shared-app",
            [input.clone()],
            [(
                "@fixture/ext".to_owned(),
                HostExternal::Source(Arc::from(b"export const x = 2;\n".as_slice())),
            )],
        )
        .unwrap();

        let registry = PackageGraphRegistry::default();
        let lease1_a = registry.install(&g1).expect("install g1 first owner");
        let lease1_b = registry.install(&g1).expect("install g1 second owner");
        let lease2 = registry
            .install(&g2)
            .expect("install g2 sharing identical logical module");
        assert!(registry.source(g1.entry_specifier().as_str()).is_some());

        // Dropping first lease of g1 decrements refcount from 2 -> 1 without evicting g1.
        drop(lease1_a);
        assert!(registry.source(g1.entry_specifier().as_str()).is_some());

        // Dropping second lease of g1 evicts g1 and hands logical_url_owners over to g2.
        drop(lease1_b);
        assert!(registry.source(g2.entry_specifier().as_str()).is_some());

        // Collision check: mismatched source at same logical URL must fail closed while g2 is active.
        std::fs::write(
            pkg_dir.join("index.js"),
            b"import { x } from '@fixture/ext';\nexport default x + 100;\n",
        )
        .unwrap();
        let g_conflict = PreparedPackageGraph::prepare(
            "@fixture/shared-app",
            [input],
            [(
                "@fixture/ext".to_owned(),
                HostExternal::Source(Arc::from(b"export const x = 3;\n".as_slice())),
            )],
        )
        .unwrap();
        assert!(registry.install(&g_conflict).is_err());

        drop(lease2);
        assert!(registry.source(g2.entry_specifier().as_str()).is_none());
        let _ = std::fs::remove_dir_all(&scratch);
    }
}
