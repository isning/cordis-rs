//! Lower level host services for the official Node resolver and `require` loader.

use deno_core::FastString;
use deno_error::JsErrorBox;
use deno_node::{NodeExtInitServices, NodeRequireLoader};
use deno_resolver::cjs::analyzer::{
    DenoAstModuleExportAnalyzer, DenoCjsCodeAnalyzer, NullNodeAnalysisCache,
};
use deno_resolver::cjs::{CjsTracker, IsCjsResolutionMode};
use deno_resolver::npm::{
    ByonmNpmResolver, ByonmNpmResolverCreateOptions, CreateInNpmPkgCheckerOptions,
    DenoInNpmPackageChecker,
};
use node_resolver::analyze::{CjsModuleExportAnalyzer, NodeCodeTranslator, NodeCodeTranslatorMode};
use node_resolver::cache::NodeResolutionSys;
use node_resolver::errors::PackageJsonLoadError;
use node_resolver::{DenoIsBuiltInNodeModuleChecker, NodeResolverOptions, PackageJsonResolver};
use std::borrow::Cow;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use sys_traits::impls::RealSys;

type Checker = DenoInNpmPackageChecker;
type FolderResolver = ByonmNpmResolver<RealSys>;
type Tracker = CjsTracker<Checker, RealSys>;
pub(crate) type Resolver = deno_node::NodeResolver<Checker, FolderResolver, RealSys>;
type Translator = NodeCodeTranslator<
    DenoCjsCodeAnalyzer<RealSys>,
    Checker,
    DenoIsBuiltInNodeModuleChecker,
    FolderResolver,
    RealSys,
>;

pub(crate) struct CjsSupport {
    tracker: Arc<Tracker>,
    translator: Arc<Translator>,
}

impl CjsSupport {
    pub(crate) fn is_cjs(
        &self,
        specifier: &deno_core::url::Url,
    ) -> Result<bool, PackageJsonLoadError> {
        self.tracker.is_maybe_cjs(
            specifier,
            deno_media_type::MediaType::from_specifier(specifier),
        )
    }

    pub(crate) async fn translate(
        &self,
        specifier: &deno_core::url::Url,
        source: String,
    ) -> Result<String, JsErrorBox> {
        self.translator
            .translate_cjs_to_esm(specifier, Some(source.into()))
            .await
            .map(|translated| translated.into_owned())
            .map_err(JsErrorBox::from_err)
    }
}

struct HostRequireLoader {
    tracker: Arc<Tracker>,
}

impl NodeRequireLoader for HostRequireLoader {
    fn ensure_read_permission<'a>(
        &self,
        permissions: &mut deno_permissions::PermissionsContainer,
        path: Cow<'a, Path>,
    ) -> Result<Cow<'a, Path>, JsErrorBox> {
        permissions
            .check_open(
                path,
                deno_permissions::OpenAccessKind::Read,
                Some("node:module.createRequire()"),
            )
            .map(|checked| checked.into_path())
            .map_err(JsErrorBox::from_err)
    }

    fn load_text_file_lossy(&self, path: &Path) -> Result<FastString, JsErrorBox> {
        let bytes = cordis_bundle::safe_fs::read_regular_file_bounded(
            path,
            crate::MAX_JS_FS_BYTES as u64,
            cordis_bundle::safe_fs::SymlinkPolicy::Follow,
        )
        .map_err(|err| JsErrorBox::generic(err.to_string()))?;
        let text = match String::from_utf8(bytes) {
            Ok(valid) => valid,
            Err(error) => String::from_utf8_lossy(&error.into_bytes()).into_owned(),
        };
        Ok(text.into())
    }

    fn is_maybe_cjs(&self, specifier: &deno_core::url::Url) -> Result<bool, PackageJsonLoadError> {
        self.tracker.is_maybe_cjs(
            specifier,
            deno_media_type::MediaType::from_specifier(specifier),
        )
    }

    fn is_maybe_cjs_from_require(
        &self,
        specifier: &deno_core::url::Url,
    ) -> Result<bool, PackageJsonLoadError> {
        self.tracker.is_maybe_cjs_from_require(
            specifier,
            deno_media_type::MediaType::from_specifier(specifier),
        )
    }
}

pub(crate) type Services = NodeExtInitServices<Checker, FolderResolver, RealSys>;

#[derive(Clone)]
pub(crate) struct PackageResolver {
    node_resolver: Arc<Resolver>,
    pkg_json_resolver: Arc<PackageJsonResolver<RealSys>>,
}

pub(crate) struct PackageEntry {
    pub(crate) specifier: deno_core::ModuleSpecifier,
    pub(crate) package_name: String,
    pub(crate) package_entry: String,
}

impl PackageResolver {
    pub(crate) fn resolve_specifier(
        &self,
        specifier: &str,
        referrer: &deno_core::ModuleSpecifier,
    ) -> anyhow::Result<deno_core::ModuleSpecifier> {
        Ok(self
            .node_resolver
            .resolve(
                specifier,
                referrer,
                node_resolver::ResolutionMode::Import,
                node_resolver::NodeResolutionKind::Execution,
            )?
            .into_url()?)
    }

    pub(crate) fn resolve_package_entry(
        &self,
        package_root: &deno_core::ModuleSpecifier,
        package_subpath: &str,
    ) -> anyhow::Result<PackageEntry> {
        let package_dir = package_root
            .to_file_path()
            .map_err(|_| anyhow::anyhow!("Node package root is not a file URL: {package_root}"))?;
        let package_json = self
            .pkg_json_resolver
            .load_package_json(&package_dir.join("package.json"))?
            .ok_or_else(|| {
                anyhow::anyhow!("package.json was not found in {}", package_dir.display())
            })?;
        let resolved = self
            .node_resolver
            .resolve_package_subpath_from_deno_module(
                &package_dir,
                (package_subpath != ".").then(|| package_subpath.trim_start_matches("./")),
                Some(package_root),
                node_resolver::ResolutionMode::Import,
                node_resolver::NodeResolutionKind::Execution,
            )?
            .into_url()?;
        let resolved_path = resolved.to_file_path().map_err(|()| {
            anyhow::anyhow!("resolved Node package entry is not a file URL: {resolved}")
        })?;
        let rel =
            cordis_permissions_contract::confined_path_strip_prefix(&resolved_path, &package_dir)
                .ok_or_else(|| {
                anyhow::anyhow!(
                    "resolved Node package entry `{}` escaped package root `{}`",
                    resolved_path.display(),
                    package_dir.display()
                )
            })?;
        let rel_utf8 = rel.to_str().ok_or_else(|| {
            anyhow::anyhow!(
                "resolved Node package entry path is not valid UTF-8: {}",
                resolved_path.display()
            )
        })?;
        let package_entry = format!("./{}", rel_utf8.replace('\\', "/"));
        Ok(PackageEntry {
            specifier: resolved,
            package_name: package_json
                .name
                .clone()
                .unwrap_or_else(|| package_dir.display().to_string()),
            package_entry,
        })
    }
}

pub(crate) fn services() -> (Services, Arc<CjsSupport>, PackageResolver) {
    let sys = RealSys;
    let node_sys = NodeResolutionSys::new(sys.clone(), None);
    let pkg_json_resolver = Arc::new(PackageJsonResolver::new(sys.clone(), None));
    let npm_folder_resolver = ByonmNpmResolver::new(ByonmNpmResolverCreateOptions {
        root_node_modules_dir: None,
        search_stop_dir: None,
        sys: node_sys.clone(),
        pkg_json_resolver: pkg_json_resolver.clone(),
    });
    let checker = Checker::new(CreateInNpmPkgCheckerOptions::Byonm);
    let node_resolver = Arc::new(deno_node::NodeResolver::new(
        checker.clone(),
        DenoIsBuiltInNodeModuleChecker,
        npm_folder_resolver.clone(),
        pkg_json_resolver.clone(),
        node_sys,
        NodeResolverOptions::default(),
    ));
    let tracker = Arc::new(Tracker::new(
        checker.clone(),
        pkg_json_resolver.clone(),
        IsCjsResolutionMode::ImplicitTypeCommonJs,
        Vec::new(),
    ));
    let code_analyzer = DenoCjsCodeAnalyzer::new(
        Arc::new(NullNodeAnalysisCache),
        tracker.clone(),
        Arc::new(DenoAstModuleExportAnalyzer::new(Arc::new(
            Default::default(),
        ))),
    );
    let export_analyzer = Arc::new(CjsModuleExportAnalyzer::new(
        code_analyzer,
        checker,
        node_resolver.clone(),
        npm_folder_resolver,
        pkg_json_resolver.clone(),
        sys.clone(),
    ));
    let cjs = Arc::new(CjsSupport {
        tracker: tracker.clone(),
        translator: Arc::new(NodeCodeTranslator::new(
            export_analyzer,
            NodeCodeTranslatorMode::ModuleLoader,
        )),
    });
    let package_resolver = PackageResolver {
        node_resolver: node_resolver.clone(),
        pkg_json_resolver: pkg_json_resolver.clone(),
    };
    (
        Services {
            node_require_loader: Rc::new(HostRequireLoader { tracker }),
            node_resolver,
            pkg_json_resolver,
            sys,
        },
        cjs,
        package_resolver,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_require_loader_and_package_resolver_enforce_utf8_and_confined_entry_contracts() {
        let _fd_guard = crate::test_harness::FdLeakGuard::capture("sync_fd_test");
        let (svc, _cjs, resolver) = services();
        let scratch = std::env::temp_dir().join(format!(
            "cordis-node-host-test-{:016x}",
            getrandom::u64().unwrap()
        ));
        std::fs::create_dir_all(&scratch).unwrap();

        let valid_js = scratch.join("valid.cjs");
        std::fs::write(&valid_js, b"module.exports = 42;\n").unwrap();
        let loaded_valid = svc
            .node_require_loader
            .load_text_file_lossy(&valid_js)
            .expect("valid cjs read");
        assert!(loaded_valid.as_str().contains("42"));

        let lossy_js = scratch.join("lossy.cjs");
        std::fs::write(&lossy_js, b"const s = '\xff';\n").unwrap();
        let loaded_lossy = svc
            .node_require_loader
            .load_text_file_lossy(&lossy_js)
            .expect("invalid utf8 falls back to lossy replacement");
        assert!(loaded_lossy.as_str().contains('\u{FFFD}'));

        assert!(
            svc.node_require_loader
                .load_text_file_lossy(&scratch.join("missing.cjs"))
                .is_err()
        );

        let non_file = deno_core::ModuleSpecifier::parse("https://example.com/pkg/").unwrap();
        assert!(resolver.resolve_package_entry(&non_file, ".").is_err());

        let pkg_url = deno_core::ModuleSpecifier::from_directory_path(&scratch).unwrap();
        assert!(resolver.resolve_package_entry(&pkg_url, ".").is_err());

        std::fs::write(
            scratch.join("package.json"),
            br#"{"name":"@test/node-pkg","version":"1.0.0","exports":{".":"./index.mjs","./sub":"./sub.mjs"}}"#,
        )
        .unwrap();
        std::fs::write(scratch.join("index.mjs"), b"export const v = 1;\n").unwrap();
        std::fs::write(scratch.join("sub.mjs"), b"export const sub = 2;\n").unwrap();

        let root_entry = resolver
            .resolve_package_entry(&pkg_url, ".")
            .expect("resolve root package entry");
        assert_eq!(root_entry.package_name, "@test/node-pkg");
        assert_eq!(root_entry.package_entry, "./index.mjs");

        let sub_entry = resolver
            .resolve_package_entry(&pkg_url, "./sub")
            .expect("resolve subpath package entry");
        assert_eq!(sub_entry.package_entry, "./sub.mjs");

        let _ = std::fs::remove_dir_all(&scratch);
    }
}
