//! Per-isolate package graph admission and V8 module resolution.

use super::*;

#[derive(Default)]
pub(super) struct CompatibilityModuleLoader {
    pub(super) graphs: PackageGraphRegistry,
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
pub(super) struct PackageGraphRegistry(Rc<RefCell<Vec<(PreparedPackageGraph, usize)>>>);

pub(super) struct PackageGraphLease {
    registry: PackageGraphRegistry,
    graph: PreparedPackageGraph,
}

impl PackageGraphRegistry {
    pub(super) fn owner_count(&self) -> usize {
        self.0.borrow().iter().map(|(_, owners)| *owners).sum()
    }

    pub(super) fn install(
        &self,
        graph: &PreparedPackageGraph,
    ) -> anyhow::Result<PackageGraphLease> {
        let mut active = self.0.borrow_mut();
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
        let mut active = self.registry.0.borrow_mut();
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

const MAX_CONFINED_CJS_BYTES: usize = 16 * 1024 * 1024;

fn read_confined_cjs_source(
    path: &std::path::Path,
    package_root: &std::path::Path,
) -> Result<String, ModuleLoaderError> {
    let canonical_root = std::fs::canonicalize(package_root).map_err(ModuleLoaderError::from_err)?;
    let canonical_target = std::fs::canonicalize(path).map_err(ModuleLoaderError::from_err)?;
    if !canonical_target.starts_with(&canonical_root) {
        return Err(ModuleLoaderError::type_error(format!(
            "permission denied loading module \"{}\": escapes package root",
            path.display()
        )));
    }
    #[cfg(unix)]
    let file = crate::permissions::open_confined_file_unix(&canonical_root, &canonical_target, false)
        .map_err(ModuleLoaderError::from_err)?;
    #[cfg(not(unix))]
    let file = std::fs::OpenOptions::new()
        .read(true)
        .open(&canonical_target)
        .map_err(ModuleLoaderError::from_err)?;
    let meta = file.metadata().map_err(ModuleLoaderError::from_err)?;
    if !meta.is_file() {
        return Err(ModuleLoaderError::type_error(format!(
            "permission denied loading module \"{}\": target is not a regular file",
            path.display()
        )));
    }
    if meta.len() > MAX_CONFINED_CJS_BYTES as u64 {
        return Err(ModuleLoaderError::type_error(format!(
            "permission denied loading module \"{}\": exceeds size limit of {MAX_CONFINED_CJS_BYTES} bytes",
            path.display()
        )));
    }
    use std::io::Read;
    let mut buf = Vec::new();
    file.take((MAX_CONFINED_CJS_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(ModuleLoaderError::from_err)?;
    if buf.len() > MAX_CONFINED_CJS_BYTES {
        return Err(ModuleLoaderError::type_error(format!(
            "permission denied loading module \"{}\": exceeds size limit of {MAX_CONFINED_CJS_BYTES} bytes",
            path.display()
        )));
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

impl CompatibilityModuleLoader {
    fn check_internal_module_access(
        &self,
        resolved: &ModuleSpecifier,
        referrer: Option<&str>,
    ) -> Result<(), ModuleLoaderError> {
        let canonical = resolved.as_str();
        if canonical == DSH_PACKAGE_SERVICE_SPECIFIER {
            let allowed_referrer = self.permission_guard.is_none()
                && referrer
                    .is_some_and(|r| r.starts_with("file:///cordis-v8-loader-catalog-provider-"));
            if !allowed_referrer {
                return Err(ModuleLoaderError::type_error(
                    "internal DSH package service module",
                ));
            }
            return Ok(());
        }
        if self.permission_guard.is_some() {
            match canonical {
                HOST_SPECIFIER | PORTABLE_SPECIFIER => {
                    if !matches!(referrer, Some(PUBLIC_SPECIFIER | PORTABLE_SPECIFIER)) {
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
                _ => {}
            }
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
        if self.permission_guard.is_none()
            && !self.node_t059
            && let Some(result) = self.graphs.0.borrow().iter().find_map(|(graph, _)| {
                if graph.source(referrer).is_some() {
                    Some(graph.resolve(specifier, referrer))
                } else {
                    None
                }
            })
        {
            return result.map_err(|error| ModuleLoaderError::type_error(error.to_string()));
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
        if self.permission_guard.is_none()
            && !self.node_t059
            && let Some(source) = self
                .graphs
                .0
                .borrow()
                .iter()
                .find_map(|(graph, _)| graph.source(module_specifier.as_str()))
        {
            return ModuleLoadResponse::Sync(Ok(ModuleSource::new(
                ModuleType::JavaScript,
                ModuleSourceCode::Bytes(source.into()),
                module_specifier,
                None,
            )));
        }
        if let Some(source) = match module_specifier.as_str() {
            DSH_PACKAGE_SERVICE_SPECIFIER => Some(include_str!("dsh_package_service.mjs")),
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
        if let Some((checker, package_root)) = &self.permission_guard {
            let check_result = if module_specifier.scheme() == "file" {
                match module_specifier.to_file_path() {
                    Ok(decoded_path) => checker.check_module_path(&decoded_path, package_root),
                    Err(()) => Err(cordis_permissions::PermissionError::Denied {
                        plugin_id: checker.grant().plugin_id.clone(),
                        permission: "js:module-import".to_owned(),
                        resource: module_specifier.as_str().to_owned(),
                        reason: "malformed file:// module URL".to_owned(),
                    }),
                }
            } else {
                checker.check_module_import(module_specifier.as_str(), package_root)
            };
            if let Err(err) = check_result {
                return ModuleLoadResponse::Sync(Err(ModuleLoaderError::type_error(format!(
                    "permission denied loading module \"{}\": {err}",
                    module_specifier.as_str()
                ))));
            }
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
                            read_confined_cjs_source(&path, &package_root)?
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
        FsModuleLoader.load(module_specifier, maybe_referrer, options)
    }
}
