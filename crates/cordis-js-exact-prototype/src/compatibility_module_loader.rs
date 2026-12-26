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
    pub(super) node_resolver: Option<Arc<node_host::Resolver>>,
    pub(super) cjs_support: Option<Arc<node_host::CjsSupport>>,
    pub(super) host_modules: BTreeMap<String, ModuleSpecifier>,
    pub(super) permission_guard: Option<(
        Arc<cordis_permissions::PermissionChecker>,
        std::path::PathBuf,
    )>,
}

/// Resolver data is local to its isolate. A lease keeps the graph installed
/// for exactly the lifetime of metadata evaluation or a guest instance.
#[derive(Clone, Default)]
pub(super) struct PackageGraphRegistry {
    entries: Rc<RefCell<Vec<(PreparedPackageGraph, usize)>>>,
    permission_guard: Option<(
        Arc<cordis_permissions::PermissionChecker>,
        std::path::PathBuf,
    )>,
}

pub(super) struct PackageGraphLease {
    registry: PackageGraphRegistry,
    graph: PreparedPackageGraph,
}

impl PackageGraphRegistry {
    pub(super) fn confined(
        checker: Arc<cordis_permissions::PermissionChecker>,
        package_root: std::path::PathBuf,
    ) -> Self {
        Self {
            entries: Rc::new(RefCell::new(Vec::new())),
            permission_guard: Some((checker, package_root)),
        }
    }

    pub(super) fn owner_count(&self) -> usize {
        self.entries.borrow().iter().map(|(_, owners)| *owners).sum()
    }

    pub(super) fn install(
        &self,
        graph: &PreparedPackageGraph,
    ) -> anyhow::Result<PackageGraphLease> {
        if let Some((checker, package_root)) = &self.permission_guard {
            graph.verify_confined(checker, package_root)?;
        }
        let mut active = self.entries.borrow_mut();
        if let Some(url) = active
            .iter()
            .find_map(|(existing, _)| existing.conflicts_with(graph))
        {
            anyhow::bail!("prepared graph URL collision has mismatched immutable source: {url}");
        }
        if let Some((_, owners)) = active.iter_mut().find(|(existing, _)| existing == graph) {
            *owners += 1;
        } else {
            active.push((graph.clone(), 1));
        }
        Ok(PackageGraphLease {
            registry: self.clone(),
            graph: graph.clone(),
        })
    }
}

impl Drop for PackageGraphLease {
    fn drop(&mut self) {
        let mut active = self.registry.entries.borrow_mut();
        let index = active
            .iter()
            .position(|(graph, _)| *graph == self.graph)
            .expect("a package graph lease owns one registration");
        if active[index].1 == 1 {
            active.remove(index);
        } else {
            active[index].1 -= 1;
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
        #[cfg(all(test, feature = "dsh-host"))]
        d07::record_edge(referrer, specifier, resolved.as_str());
        Ok(resolved)
    }

    fn load(
        &self,
        module_specifier: &ModuleSpecifier,
        maybe_referrer: Option<&ModuleLoadReferrer>,
        options: ModuleLoadOptions,
    ) -> ModuleLoadResponse {
        let response = self.load_module(module_specifier, maybe_referrer, options);
        #[cfg(all(test, feature = "dsh-host"))]
        let response = d07::record_load(module_specifier, response);
        response
    }
}

const MAX_CONFINED_MODULE_BYTES: usize = 16 * 1024 * 1024;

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
    pkg_dir
        .read_file_utf8_bounded(&rel, MAX_CONFINED_MODULE_BYTES as u64)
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
            let is_top_level_host_preload = matches!(
                referrer_base,
                None | Some("" | "." | "-no-referrer-")
            ) && self.host_wrappers.contains(base);
            if resolved.scheme() == "ext" || base == INTERNAL_BRIDGE_SPECIFIER {
                let allowed_referrer = matches!(referrer_base, Some(HOST_SPECIFIER))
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
                    let allowed_referrer = matches!(
                        referrer_base,
                        Some(PUBLIC_SPECIFIER | PORTABLE_SPECIFIER)
                    ) || referrer_base
                        .is_some_and(|r| self.host_wrappers.contains(r));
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
            && let Some(result) = self.graphs.entries.borrow().iter().find_map(|(graph, _)| {
                if graph.source(referrer).is_some() {
                    Some(graph.resolve(specifier, referrer))
                } else {
                    None
                }
            })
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
            && let Some(source) = self
                .graphs
                .entries
                .borrow()
                .iter()
                .find_map(|(graph, _)| graph.source(module_specifier.as_str()))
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
            DSH_PACKAGE_SERVICE_SPECIFIER => Some(include_str!("dsh_package_service.mjs")),
            INTERNAL_BRIDGE_SPECIFIER => Some(INTERNAL_BRIDGE_SOURCE),
            PUBLIC_SPECIFIER => Some(PUBLIC_SOURCE),
            PORTABLE_SPECIFIER => Some(PORTABLE_SOURCE),
            _ => None,
        } {
            return ModuleLoadResponse::Sync(Ok(ModuleSource::new(
                ModuleType::JavaScript,
                ModuleSourceCode::String(source.to_owned().into()),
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
        if module_specifier.as_str() == LOADER_SPECIFIER {
            return ModuleLoadResponse::Sync(Ok(ModuleSource::new(
                ModuleType::JavaScript,
                ModuleSourceCode::String(LOADER_SOURCE.to_owned().into()),
                module_specifier,
                None,
            )));
        }
        if let Err(err) = self.check_permission_guard(module_specifier) {
            return ModuleLoadResponse::Sync(Err(err));
        }
        if let Some(cjs) = &self.cjs_support
            && module_specifier.scheme() == "file"
        {
            match cjs.is_cjs(module_specifier) {
                Ok(true) => {
                    let specifier = module_specifier.clone();
                    let cjs = cjs.clone();
                    let confined_root = self
                        .permission_guard
                        .as_ref()
                        .map(|(_, root)| root.clone());
                    return ModuleLoadResponse::Async(Box::pin(async move {
                        let path = specifier
                            .to_file_path()
                            .map_err(|_| ModuleLoaderError::type_error("invalid file URL"))?;
                        let source = if let Some(package_root) = confined_root {
                            read_confined_module_source(&path, &package_root)?
                        } else {
                            let bytes =
                                std::fs::read(path).map_err(ModuleLoaderError::from_err)?;
                            String::from_utf8_lossy(&bytes).into_owned()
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
