//! Immutable, source-preserving multi-package graphs for the V8 compatibility domain.

use cordis_package::{
    ModuleGraphBuilder, ModuleTarget, PackageReader, PreparedModuleGraph, Sha256Digest,
};
use deno_core::ModuleSpecifier;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use thiserror::Error;

/// One package supplied to graph preparation.
#[derive(Clone, Debug)]
pub struct PackageInput {
    root: PathBuf,
    root_url: ModuleSpecifier,
}

impl PackageInput {
    /// Bind an on-disk package root to its stable module URL root.
    pub fn new(root: impl Into<PathBuf>, root_url: ModuleSpecifier) -> Self {
        Self {
            root: root.into(),
            root_url,
        }
    }
}

/// A bare specifier intentionally owned by the host rather than JavaScript packages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostExternal {
    /// The Rust-backed Cordis virtual module.
    Cordis,
    /// A declared seam whose carrier is deliberately not installed yet.
    Unresolved,
    /// An immutable JavaScript module supplied by the host.
    Source(Arc<[u8]>),
    /// A module already installed by another host extension.
    Module(ModuleSpecifier),
}

/// Stable failure stage at the compatibility graph seam.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackageGraphPhase {
    /// Immutable manifests and module sources are being prepared.
    Prepare,
    /// A V8 module request is being linked against the prepared closure.
    Link,
}

/// Closed graph preparation/link failure.
#[derive(Debug, Error)]
#[error("{phase:?} package graph failed for `{specifier}`: {diagnostic}")]
pub struct PackageGraphError {
    phase: PackageGraphPhase,
    specifier: String,
    diagnostic: String,
}

impl PackageGraphError {
    /// Exact failed phase.
    pub fn phase(&self) -> PackageGraphPhase {
        self.phase
    }
    /// Exact request rejected at that phase.
    pub fn specifier(&self) -> &str {
        &self.specifier
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PreparedPackageNode {
    root_url: ModuleSpecifier,
    manifest: Arc<[u8]>,
    graph: PreparedModuleGraph,
}

/// Reusable immutable graph with one singleton URL identity per package module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedPackageGraph {
    entry_package: Arc<str>,
    namespace: Arc<str>,
    packages: Arc<BTreeMap<String, PreparedPackageNode>>,
    logical_modules: Arc<BTreeMap<String, Arc<[u8]>>>,
    modules: Arc<BTreeMap<String, Arc<[u8]>>>,
    redirects: Arc<BTreeMap<(String, String), String>>,
    externals: Arc<BTreeMap<String, HostExternal>>,
}

impl PreparedPackageGraph {
    /// Prepare package roots using official export selection and module analysis.
    pub fn prepare(
        entry_package: impl Into<String>,
        inputs: impl IntoIterator<Item = PackageInput>,
        externals: impl IntoIterator<Item = (String, HostExternal)>,
    ) -> Result<Self, PackageGraphError> {
        let entry_package = entry_package.into();
        let externals = externals.into_iter().collect::<BTreeMap<_, _>>();
        let mut packages = BTreeMap::new();
        let pkg_json_rel = cordis_bundle::SafeRelPath::parse("package.json")
            .expect("static package.json relative path");
        for input in inputs {
            let pkg_dir = cordis_bundle::ConfinedDir::open_root(&input.root).map_err(|error| {
                failure(
                    PackageGraphPhase::Prepare,
                    input.root.display().to_string(),
                    error,
                )
            })?;
            let manifest = pkg_dir
                .read_file_bounded(&pkg_json_rel, crate::MAX_JS_MANIFEST_BYTES as u64)
                .map_err(|error| {
                    failure(
                        PackageGraphPhase::Prepare,
                        input.root.display().to_string(),
                        error,
                    )
                })?;
            let package = PackageReader::new()
                .read(cordis_package::PackageSource::bytes(&manifest))
                .map_err(|error| {
                    failure(
                        PackageGraphPhase::Prepare,
                        input.root.display().to_string(),
                        error,
                    )
                })?;
            let graph = ModuleGraphBuilder::new()
                .build_package_subpath(&package, &input.root, ".", ["import", "default"])
                .map_err(|error| failure(PackageGraphPhase::Prepare, package.name(), error))?;
            let name = package.name().to_owned();
            if packages
                .insert(
                    name.clone(),
                    PreparedPackageNode {
                        root_url: input.root_url,
                        manifest: Arc::from(manifest),
                        graph,
                    },
                )
                .is_some()
            {
                return Err(failure(
                    PackageGraphPhase::Prepare,
                    name,
                    "duplicate package identity",
                ));
            }
        }
        if !packages.contains_key(&entry_package) {
            return Err(failure(
                PackageGraphPhase::Prepare,
                &entry_package,
                "entry package is absent",
            ));
        }

        let mut modules = BTreeMap::new();
        let mut redirects = BTreeMap::new();
        for node in packages.values() {
            for module in node.graph.modules().values() {
                let url = module_url(&node.root_url, module.id().as_str())?;
                if modules
                    .insert(url.clone(), Arc::<[u8]>::from(module.source()))
                    .is_some()
                {
                    return Err(failure(
                        PackageGraphPhase::Prepare,
                        url,
                        "duplicate module URL",
                    ));
                }
                for edge in module.edges() {
                    let target = match edge.target() {
                        ModuleTarget::Internal(id) => module_url(&node.root_url, id.as_str())?,
                        ModuleTarget::External(request) => {
                            if request == "cordis" || request == "@deepseek-ai/cordis" {
                                "cordis:host".to_owned()
                            } else if let Some((dependency, subpath)) = split_bare(request) {
                                if let Some(dependency_node) = packages.get(dependency) {
                                    if subpath != "." {
                                        return Err(failure(
                                            PackageGraphPhase::Prepare,
                                            request,
                                            "package subpath was not prepared",
                                        ));
                                    }
                                    module_url(
                                        &dependency_node.root_url,
                                        dependency_node.graph.entry().as_str(),
                                    )?
                                } else if externals.contains_key(request) {
                                    format!("cordis:external/{request}")
                                } else {
                                    return Err(failure(
                                        PackageGraphPhase::Prepare,
                                        request,
                                        "unknown external is not declared",
                                    ));
                                }
                            } else if externals.contains_key(request) {
                                format!("cordis:external/{request}")
                            } else {
                                return Err(failure(
                                    PackageGraphPhase::Prepare,
                                    request,
                                    "unknown external is not declared",
                                ));
                            }
                        }
                        _ => {
                            return Err(failure(
                                PackageGraphPhase::Prepare,
                                edge.specifier(),
                                "unsupported module target",
                            ));
                        }
                    };
                    redirects.insert((url.clone(), edge.specifier().to_owned()), target);
                }
            }
        }
        let mut digest = Sha256::new();
        hash_field(&mut digest, b"entry", entry_package.as_bytes());
        for (name, node) in &packages {
            hash_field(&mut digest, b"package", name.as_bytes());
            hash_field(&mut digest, b"root", node.root_url.as_str().as_bytes());
            hash_field(&mut digest, b"manifest", &node.manifest);
        }
        for (url, source) in &modules {
            hash_field(&mut digest, b"module-url", url.as_bytes());
            hash_field(&mut digest, b"module-source", source);
        }
        for ((referrer, request), target) in &redirects {
            hash_field(&mut digest, b"edge-referrer", referrer.as_bytes());
            hash_field(&mut digest, b"edge-request", request.as_bytes());
            hash_field(&mut digest, b"edge-target", target.as_bytes());
        }
        for (name, external) in &externals {
            hash_external(&mut digest, name, external);
        }
        let raw_digest: [u8; 32] = digest.finalize().into();
        let mut hex_buf = [0_u8; 64];
        cordis_bundle::encode_lower_hex(&raw_digest, &mut hex_buf);
        let namespace = std::str::from_utf8(&hex_buf).expect("lower hex is valid ASCII");
        let logical_modules = Arc::new(modules);
        let modules = logical_modules
            .iter()
            .map(|(url, source)| (namespaced_url(url, namespace), Arc::clone(source)))
            .collect();
        let redirects = redirects
            .into_iter()
            .map(|((referrer, request), target)| {
                let referrer = namespaced_url(&referrer, namespace);
                let target = if target != "cordis:host" {
                    namespaced_url(&target, namespace)
                } else {
                    target
                };
                ((referrer, request), target)
            })
            .collect();
        Ok(Self {
            entry_package: entry_package.into(),
            namespace: namespace.into(),
            packages: Arc::new(packages),
            logical_modules,
            modules: Arc::new(modules),
            redirects: Arc::new(redirects),
            externals: Arc::new(externals),
        })
    }

    pub(crate) fn entry_specifier(&self) -> ModuleSpecifier {
        let node = &self.packages[self.entry_package.as_ref()];
        ModuleSpecifier::parse(&namespaced_url(
            &module_url(&node.root_url, node.graph.entry().as_str()).expect("prepared URL"),
            &self.namespace,
        ))
        .expect("prepared specifier")
    }

    pub(crate) fn entry_package(&self) -> &str {
        &self.entry_package
    }

    pub(crate) fn verify_confined(
        &self,
        checker: &cordis_permissions::PermissionChecker,
        package_root: &std::path::Path,
    ) -> anyhow::Result<()> {
        let check_file_url = |raw: &str, label: &str| -> anyhow::Result<()> {
            let url = ModuleSpecifier::parse(raw).map_err(|err| {
                anyhow::anyhow!(
                    "prepared package graph contains invalid {label} specifier '{raw}': {err}"
                )
            })?;
            if url.scheme() != "file" {
                anyhow::bail!(
                    "prepared package graph {label} specifier '{raw}' must use file:// scheme in confined mode"
                );
            }
            if let Some(host) = url.host_str()
                && !host.is_empty()
                && !host.eq_ignore_ascii_case("localhost")
            {
                anyhow::bail!(
                    "prepared package graph {label} specifier '{raw}' must not specify remote host"
                );
            }
            let path = url.to_file_path().map_err(|()| {
                anyhow::anyhow!(
                    "prepared package graph {label} specifier '{raw}' is not a valid local file path"
                )
            })?;
            checker
                .check_module_path(&path, package_root)
                .map_err(|err| {
                    anyhow::anyhow!(
                        "permission denied for prepared package graph {label} specifier '{raw}': {err}"
                    )
                })
        };

        check_file_url(self.entry_specifier().as_str(), "entry")?;
        for node in self.packages.values() {
            check_file_url(node.root_url.as_str(), "package root")?;
        }
        for url in self.modules.keys() {
            check_file_url(url, "module")?;
        }
        for ((referrer, request), target) in self.redirects.iter() {
            check_file_url(referrer, "redirect referrer")?;
            if target == "cordis:host" && (request == "cordis" || request == "@deepseek-ai/cordis")
            {
                continue;
            }
            if let Some(name) = external_name(target)
                && let Some(HostExternal::Module(specifier)) = self.externals.get(name)
            {
                check_file_url(specifier.as_str(), "external module")?;
                continue;
            }
            check_file_url(target, "redirect target")?;
        }
        for (name, external) in self.externals.iter() {
            match external {
                HostExternal::Cordis if name == "cordis" || name == "@deepseek-ai/cordis" => {}
                HostExternal::Module(specifier) => {
                    check_file_url(specifier.as_str(), "external module")?;
                }
                _ => {
                    anyhow::bail!(
                        "prepared package graph external '{name}' is not allowed in confined mode"
                    );
                }
            }
        }
        Ok(())
    }

    pub(crate) fn resolve(
        &self,
        request: &str,
        referrer: &str,
    ) -> Result<ModuleSpecifier, PackageGraphError> {
        if request == "cordis" || request == "@deepseek-ai/cordis" {
            return ModuleSpecifier::parse("cordis:host")
                .map_err(|e| failure(PackageGraphPhase::Link, request, e));
        }
        let target = self
            .redirects
            .get(&(referrer.to_owned(), request.to_owned()))
            .ok_or_else(|| {
                failure(
                    PackageGraphPhase::Link,
                    request,
                    format!("edge was not present in prepared module {referrer}"),
                )
            })?;
        if let Some(name) = external_name(target)
            && self.externals.get(name) == Some(&HostExternal::Unresolved)
        {
            return Err(failure(
                PackageGraphPhase::Link,
                name,
                "declared host external has no carrier",
            ));
        }
        if let Some(name) = external_name(target)
            && let Some(HostExternal::Module(specifier)) = self.externals.get(name)
        {
            return Ok(specifier.clone());
        }
        ModuleSpecifier::parse(target).map_err(|e| failure(PackageGraphPhase::Link, request, e))
    }

    pub(crate) fn source(&self, url: &str) -> Option<Arc<[u8]>> {
        self.modules.get(url).cloned().or_else(|| {
            let (logical, namespace) = url.split_once("?cordis-graph=")?;
            if namespace != self.namespace.as_ref() {
                return None;
            }
            let name = external_name(logical)?;
            match self.externals.get(name)? {
                HostExternal::Source(source) => Some(Arc::clone(source)),
                _ => None,
            }
        })
    }

    pub(crate) fn namespace(&self) -> &str {
        &self.namespace
    }

    pub(crate) fn logical_modules(&self) -> &BTreeMap<String, Arc<[u8]>> {
        &self.logical_modules
    }

    pub(crate) fn module_urls(&self) -> impl Iterator<Item = &str> {
        self.modules.keys().map(String::as_str)
    }

    pub(crate) fn external_urls(&self) -> impl Iterator<Item = String> + '_ {
        let ns = self.namespace.as_ref();
        self.externals
            .keys()
            .map(move |name| format!("cordis:external/{name}?cordis-graph={ns}"))
    }

    /// Number of unique unchanged module sources in the closure.
    #[cfg(test)]
    pub(crate) fn conflicts_with(&self, other: &Self) -> Option<String> {
        self.logical_modules.iter().find_map(|(logical, source)| {
            other
                .logical_modules
                .get(logical)
                .is_some_and(|other_source| other_source.as_ref() != source.as_ref())
                .then(|| logical.clone())
        })
    }

    /// Number of unique unchanged module sources in the closure.
    pub fn module_count(&self) -> usize {
        self.modules.len()
    }
    /// Package names participating in the singleton graph.
    pub fn package_names(&self) -> impl Iterator<Item = &str> {
        self.packages.keys().map(String::as_str)
    }
    /// Entry-source hash for audit evidence.
    pub fn entry_sha256(&self, package: &str) -> Option<Sha256Digest> {
        let node = self.packages.get(package)?;
        Some(
            node.graph
                .module(node.graph.entry().as_str())?
                .source_sha256(),
        )
    }

    /// Exact immutable manifest, module, and host-source bytes used by this closure.
    pub fn evidence_files(&self) -> Vec<(String, Arc<[u8]>)> {
        let mut files = Vec::new();
        for (name, node) in self.packages.iter() {
            files.push((format!("manifest:{name}"), Arc::clone(&node.manifest)));
        }
        files.extend(
            self.modules
                .iter()
                .map(|(url, source)| (url.clone(), Arc::clone(source))),
        );
        files.push((
            "graph:identity".to_owned(),
            Arc::from(self.canonical_evidence()),
        ));
        files.extend(
            self.externals
                .iter()
                .filter_map(|(name, external)| match external {
                    HostExternal::Source(source) => {
                        Some((format!("cordis:external/{name}"), Arc::clone(source)))
                    }
                    _ => None,
                }),
        );
        files.sort_by(|left, right| left.0.cmp(&right.0));
        files
    }

    fn canonical_evidence(&self) -> Vec<u8> {
        let mut out = Vec::new();
        evidence_field(&mut out, b"entry", self.entry_package.as_bytes());
        evidence_field(&mut out, b"namespace", self.namespace.as_bytes());
        for (name, node) in self.packages.iter() {
            evidence_field(&mut out, b"package", name.as_bytes());
            evidence_field(&mut out, b"root", node.root_url.as_str().as_bytes());
            evidence_field(&mut out, b"manifest", &node.manifest);
        }
        for (url, source) in self.modules.iter() {
            evidence_field(&mut out, b"module-url", url.as_bytes());
            evidence_field(&mut out, b"module-source", source);
        }
        for ((referrer, request), target) in self.redirects.iter() {
            evidence_field(&mut out, b"edge-referrer", referrer.as_bytes());
            evidence_field(&mut out, b"edge-request", request.as_bytes());
            evidence_field(&mut out, b"edge-target", target.as_bytes());
        }
        for (name, external) in self.externals.iter() {
            evidence_field(&mut out, b"external-name", name.as_bytes());
            match external {
                HostExternal::Cordis => evidence_field(&mut out, b"external-kind", b"cordis"),
                HostExternal::Unresolved => {
                    evidence_field(&mut out, b"external-kind", b"unresolved")
                }
                HostExternal::Source(source) => {
                    evidence_field(&mut out, b"external-kind", b"source");
                    evidence_field(&mut out, b"external-source", source);
                }
                HostExternal::Module(specifier) => {
                    evidence_field(&mut out, b"external-kind", b"module");
                    evidence_field(
                        &mut out,
                        b"external-specifier",
                        specifier.as_str().as_bytes(),
                    );
                }
            }
        }
        out
    }
}

fn external_name(url: &str) -> Option<&str> {
    url.strip_prefix("cordis:external/")?.split('?').next()
}

fn hash_field(digest: &mut Sha256, tag: &[u8], value: &[u8]) {
    digest.update((tag.len() as u64).to_le_bytes());
    digest.update(tag);
    digest.update((value.len() as u64).to_le_bytes());
    digest.update(value);
}

fn hash_external(digest: &mut Sha256, name: &str, external: &HostExternal) {
    hash_field(digest, b"external-name", name.as_bytes());
    match external {
        HostExternal::Cordis => hash_field(digest, b"external-kind", b"cordis"),
        HostExternal::Unresolved => hash_field(digest, b"external-kind", b"unresolved"),
        HostExternal::Source(source) => {
            hash_field(digest, b"external-kind", b"source");
            hash_field(digest, b"external-source", source);
        }
        HostExternal::Module(specifier) => {
            hash_field(digest, b"external-kind", b"module");
            hash_field(digest, b"external-specifier", specifier.as_str().as_bytes());
        }
    }
}

fn evidence_field(out: &mut Vec<u8>, tag: &[u8], value: &[u8]) {
    out.extend_from_slice(&(tag.len() as u64).to_le_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(&(value.len() as u64).to_le_bytes());
    out.extend_from_slice(value);
}

fn namespaced_url(url: &str, namespace: &str) -> String {
    format!("{url}?cordis-graph={namespace}")
}

fn module_url(root: &ModuleSpecifier, id: &str) -> Result<String, PackageGraphError> {
    root.join(id.trim_start_matches("./"))
        .map(|url| url.to_string())
        .map_err(|e| failure(PackageGraphPhase::Prepare, id, e))
}

fn split_bare(request: &str) -> Option<(&str, &str)> {
    if request.starts_with('.') || request.contains(':') {
        return None;
    }
    if request.starts_with('@') {
        let mut slash = request.match_indices('/');
        slash.next()?;
        let second = slash.next().map(|(index, _)| index);
        Some(second.map_or((request, "."), |index| {
            (&request[..index], &request[index + 1..])
        }))
    } else {
        Some(request.find('/').map_or((request, "."), |index| {
            (&request[..index], &request[index + 1..])
        }))
    }
}

fn failure(
    phase: PackageGraphPhase,
    specifier: impl Into<String>,
    error: impl std::fmt::Display,
) -> PackageGraphError {
    PackageGraphError {
        phase,
        specifier: specifier.into(),
        diagnostic: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/t056")
            .join(name)
    }

    #[test]
    fn official_exports_and_module_graph_form_one_singleton_closure() {
        let graph = PreparedPackageGraph::prepare(
            "@fixture/app",
            [
                PackageInput::new(
                    fixture("app"),
                    ModuleSpecifier::parse("cordis-package://app/").unwrap(),
                ),
                PackageInput::new(
                    fixture("dependency"),
                    ModuleSpecifier::parse("cordis-package://dependency/").unwrap(),
                ),
            ],
            [],
        )
        .unwrap();

        assert_eq!(graph.module_count(), 3);
        assert!(
            graph
                .entry_specifier()
                .as_str()
                .starts_with("cordis-package://app/lib/index.js?cordis-graph=")
        );
        assert_eq!(
            graph
                .entry_sha256("@fixture/dependency")
                .unwrap()
                .to_hex(),
            "57face33e60fb88709785931cefa38525ba057260fc78e6de21d447ac387d6ed"
        );
        let referrer = graph.entry_specifier();
        let relative = graph.resolve("./relative.js", referrer.as_str()).unwrap();
        assert_eq!(
            relative,
            graph.resolve("./relative.js", referrer.as_str()).unwrap()
        );
        assert!(
            graph
                .resolve("@fixture/dependency", referrer.as_str())
                .unwrap()
                .as_str()
                .starts_with("cordis-package://dependency/dist/root.js?cordis-graph=")
        );
        assert_eq!(
            graph.resolve("cordis", referrer.as_str()).unwrap().as_str(),
            "cordis:host"
        );
    }

    #[test]
    fn distinct_packages_cannot_publish_the_same_module_url() {
        let root_url = ModuleSpecifier::parse("cordis-package://shared/").unwrap();
        let error = PreparedPackageGraph::prepare(
            "@fixture/collision",
            [
                PackageInput::new(fixture("collision"), root_url.clone()),
                PackageInput::new(fixture("lease-counter"), root_url),
            ],
            [],
        )
        .expect_err("two distinct sources cannot occupy one module URL");
        assert_eq!(error.phase(), PackageGraphPhase::Prepare);
        assert_eq!(error.specifier(), "cordis-package://shared/index.js");
        assert_eq!(error.diagnostic, "duplicate module URL");
    }

    #[test]
    fn unknown_and_declared_unresolved_externals_have_exact_phases() {
        let input = PackageInput::new(
            fixture("app"),
            ModuleSpecifier::parse("cordis-package://app/").unwrap(),
        );
        let error = PreparedPackageGraph::prepare("@fixture/app", [input.clone()], [])
            .expect_err("bare dependency is not ambient");
        assert_eq!(error.phase(), PackageGraphPhase::Prepare);
        assert_eq!(error.specifier(), "@fixture/dependency");

        let graph = PreparedPackageGraph::prepare(
            "@fixture/app",
            [input],
            [("@fixture/dependency".to_owned(), HostExternal::Unresolved)],
        )
        .unwrap();
        let error = graph
            .resolve("@fixture/dependency", graph.entry_specifier().as_str())
            .unwrap_err();
        assert_eq!(error.phase(), PackageGraphPhase::Link);
        assert_eq!(error.specifier(), "@fixture/dependency");
    }

    #[test]
    fn host_external_source_and_module_are_linkable_prepared_inputs() {
        let input = PackageInput::new(
            fixture("app"),
            ModuleSpecifier::parse("cordis-package://app/").unwrap(),
        );
        let source = Arc::<[u8]>::from(b"export const fetch = () => 'host'".as_slice());
        let graph = PreparedPackageGraph::prepare(
            "@fixture/app",
            [input.clone()],
            [(
                "@fixture/dependency".to_owned(),
                HostExternal::Source(source.clone()),
            )],
        )
        .unwrap();
        let linked = graph
            .resolve("@fixture/dependency", graph.entry_specifier().as_str())
            .unwrap();
        assert!(
            linked
                .as_str()
                .starts_with("cordis:external/@fixture/dependency?cordis-graph=")
        );
        assert_eq!(graph.source(linked.as_str()).unwrap(), source);

        let other = PreparedPackageGraph::prepare(
            "@fixture/app",
            [input.clone()],
            [(
                "@fixture/dependency".to_owned(),
                HostExternal::Source(Arc::from(b"export const fetch = () => 'other'".as_slice())),
            )],
        )
        .unwrap();
        let other_linked = other
            .resolve("@fixture/dependency", other.entry_specifier().as_str())
            .unwrap();
        assert_ne!(
            linked, other_linked,
            "external source identity must namespace its URL"
        );
        assert!(graph.conflicts_with(&other).is_none());
        assert!(graph.source(other_linked.as_str()).is_none());
        assert!(other.source(linked.as_str()).is_none());
        assert!(
            graph
                .source("cordis:external/@fixture/dependency")
                .is_none()
        );

        let installed = ModuleSpecifier::parse("ext:carrier/undici.js").unwrap();
        let graph = PreparedPackageGraph::prepare(
            "@fixture/app",
            [input],
            [(
                "@fixture/dependency".to_owned(),
                HostExternal::Module(installed.clone()),
            )],
        )
        .unwrap();
        assert_eq!(
            graph
                .resolve("@fixture/dependency", graph.entry_specifier().as_str())
                .unwrap(),
            installed
        );
    }

    #[test]
    fn prepare_rejects_missing_root_missing_manifest_and_duplicate_package_identity() {
        let _fd_guard = crate::test_harness::FdLeakGuard::capture("sync_fd_test");
        let missing_dir = std::env::temp_dir().join(format!(
            "cordis-pkg-graph-missing-{:016x}",
            getrandom::u64().unwrap()
        ));
        let missing_url = ModuleSpecifier::parse("file:///tmp/cordis-pkg-graph-missing/").unwrap();
        let err_missing = PreparedPackageGraph::prepare(
            "@fixture/missing",
            [PackageInput::new(&missing_dir, missing_url)],
            [],
        )
        .unwrap_err();
        assert_eq!(err_missing.phase(), PackageGraphPhase::Prepare);

        let scratch = std::env::temp_dir().join(format!(
            "cordis-pkg-graph-bounds-{:016x}",
            getrandom::u64().unwrap()
        ));
        std::fs::create_dir_all(&scratch).unwrap();
        let scratch_url = ModuleSpecifier::from_directory_path(&scratch).unwrap();
        let err_no_pkg = PreparedPackageGraph::prepare(
            "@fixture/no-manifest",
            [PackageInput::new(&scratch, scratch_url.clone())],
            [],
        )
        .unwrap_err();
        assert_eq!(err_no_pkg.phase(), PackageGraphPhase::Prepare);

        std::fs::write(scratch.join("package.json"), b"{invalid-json").unwrap();
        let err_bad_json = PreparedPackageGraph::prepare(
            "@fixture/bad-manifest",
            [PackageInput::new(&scratch, scratch_url.clone())],
            [],
        )
        .unwrap_err();
        assert_eq!(err_bad_json.phase(), PackageGraphPhase::Prepare);

        std::fs::write(
            scratch.join("package.json"),
            br#"{"name":"@fixture/dup","version":"1.0.0","type":"module","exports":"./index.js"}"#,
        )
        .unwrap();
        std::fs::write(scratch.join("index.js"), b"export default 1;\n").unwrap();
        let dup_input = PackageInput::new(&scratch, scratch_url);
        let err_dup =
            PreparedPackageGraph::prepare("@fixture/dup", [dup_input.clone(), dup_input], [])
                .unwrap_err();
        assert_eq!(err_dup.phase(), PackageGraphPhase::Prepare);
        assert_eq!(err_dup.specifier(), "@fixture/dup");
        let _ = std::fs::remove_dir_all(&scratch);
    }
}
