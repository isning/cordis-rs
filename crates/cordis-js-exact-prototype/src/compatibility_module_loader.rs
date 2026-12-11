//! Per-isolate package graph admission and V8 module resolution.

use super::*;

#[derive(Default)]
pub(super) struct CompatibilityModuleLoader {
    pub(super) graphs: PackageGraphRegistry,
    pub(super) node_t059: bool,
    pub(super) node_resolver: Option<Arc<node_host::Resolver>>,
    pub(super) cjs_support: Option<Arc<node_host::CjsSupport>>,
    pub(super) host_modules: BTreeMap<String, ModuleSpecifier>,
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

impl CompatibilityModuleLoader {
    fn resolve_module(
        &self,
        specifier: &str,
        referrer: &str,
        _kind: ResolutionKind,
    ) -> Result<ModuleSpecifier, ModuleLoaderError> {
        if self.node_t059 && specifier.starts_with("node:") {
            return ModuleSpecifier::parse(specifier).map_err(ModuleLoaderError::from_err);
        }
        if !self.node_t059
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
        if specifier == DSH_PACKAGE_SERVICE_SPECIFIER {
            if referrer.starts_with("file:///cordis-v8-loader-catalog-provider-") {
                return ModuleSpecifier::parse(specifier).map_err(ModuleLoaderError::from_err);
            }
            return Err(ModuleLoaderError::type_error(
                "internal DSH package service module",
            ));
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
        if !self.node_t059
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
        if let Some(cjs) = &self.cjs_support
            && module_specifier.scheme() == "file"
        {
            match cjs.is_cjs(module_specifier) {
                Ok(true) => {
                    let specifier = module_specifier.clone();
                    let cjs = cjs.clone();
                    return ModuleLoadResponse::Async(Box::pin(async move {
                        let path = specifier
                            .to_file_path()
                            .map_err(|_| ModuleLoaderError::type_error("invalid file URL"))?;
                        let source = std::fs::read(path).map_err(ModuleLoaderError::from_err)?;
                        let source = String::from_utf8_lossy(&source).into_owned();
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
