//! Deterministic, source-preserving ECMAScript module-graph preparation.

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

use cordis_permissions_contract::{
    BoundedReadError, SymlinkPolicy, confined_path_strip_prefix, join_slash_segments,
    read_regular_file_bounded,
};
use oxc_allocator::Allocator;
use oxc_module_lexer::{ImportType, ModuleLexer};
use oxc_parser::Parser;
use oxc_span::SourceType;
use sha2::{Digest as _, Sha256};
use thiserror::Error;

use crate::{
    ExportTarget, MAX_MODULE_SOURCE_BYTES, PackageError, PackageKind, PackagePath, PreparedPackage,
    Sha256Digest, has_forbidden_path_char,
};

/// Stable package-relative identity of one module source.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModuleId(String);

impl ModuleId {
    /// Return the canonical `./`-prefixed package-relative identity.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for ModuleId {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

/// Whether one source edge is eager or a literal dynamic entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ModuleEdgeKind {
    /// Static import, export-from, or export-star.
    Static,
    /// Literal `import("specifier")`; preserved as dynamic while its source is prepared.
    Dynamic,
}

/// Resolved target of one module edge.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModuleTarget {
    /// One exact package-internal module identity.
    Internal(ModuleId),
    /// A bare or environment URL-like specifier retained for a later package/environment resolver.
    External(String),
}

/// One import/export edge in source declaration order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleEdge {
    kind: ModuleEdgeKind,
    specifier: String,
    target: ModuleTarget,
}

impl ModuleEdge {
    /// Static or literal-dynamic classification.
    pub fn kind(&self) -> ModuleEdgeKind {
        self.kind
    }

    /// Exact decoded source specifier.
    pub fn specifier(&self) -> &str {
        &self.specifier
    }

    /// Internal identity or retained external request.
    pub fn target(&self) -> &ModuleTarget {
        &self.target
    }
}

/// One unchanged module source and its prepared edges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedModule {
    id: ModuleId,
    source_sha256: Sha256Digest,
    source: Vec<u8>,
    edges: Vec<ModuleEdge>,
}

impl PreparedModule {
    /// Canonical package-relative module identity.
    pub fn id(&self) -> &ModuleId {
        &self.id
    }

    /// SHA-256 of the exact unchanged source bytes.
    pub fn source_sha256(&self) -> Sha256Digest {
        self.source_sha256
    }

    /// Exact unchanged source bytes supplied to the parser and later runner.
    pub fn source(&self) -> &[u8] {
        &self.source
    }

    /// Import/export edges in source declaration order.
    pub fn edges(&self) -> &[ModuleEdge] {
        &self.edges
    }
}

/// Cacheable deterministic graph for one package entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedModuleGraph {
    package_name: String,
    manifest_sha256: Sha256Digest,
    entry: ModuleId,
    modules: BTreeMap<ModuleId, PreparedModule>,
    graph_sha256: Sha256Digest,
}

impl PreparedModuleGraph {
    /// Package name frozen by the metadata reader.
    pub fn package_name(&self) -> &str {
        &self.package_name
    }

    /// Exact manifest identity participating in the graph cache key.
    pub fn manifest_sha256(&self) -> Sha256Digest {
        self.manifest_sha256
    }

    /// Root module identity.
    pub fn entry(&self) -> &ModuleId {
        &self.entry
    }

    /// Every unique package-internal module, keyed canonically.
    pub fn modules(&self) -> &BTreeMap<ModuleId, PreparedModule> {
        &self.modules
    }

    /// Look up one canonical package-relative module.
    pub fn module(&self, id: &str) -> Option<&PreparedModule> {
        self.modules.get(id)
    }

    /// Deterministic cache identity covering manifest, entry, source identities and edges.
    pub fn graph_sha256(&self) -> Sha256Digest {
        self.graph_sha256
    }
}

/// Stage at which graph preparation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ModuleGraphPhase {
    /// Validate and contain the requested entry.
    ResolveEntry,
    /// Read or decode one unchanged source.
    ReadSource,
    /// Parse one ECMAScript module.
    ParseModule,
    /// Classify its import/export declarations.
    AnalyzeModule,
    /// Resolve one package-internal relative edge.
    ResolveImport,
}

/// Terminal result for every graph preparation error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModuleGraphTerminalState {
    /// No partial graph is published.
    Failed,
}

/// Exact failure from deterministic module-graph preparation.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ModuleGraphError {
    /// Package root, entry, or import target could not be resolved safely.
    #[error("{phase:?} failed for `{request}`: {diagnostic}")]
    Resolution {
        /// Exact failure phase.
        phase: ModuleGraphPhase,
        /// Entry or import request.
        request: String,
        /// Stable diagnostic.
        diagnostic: String,
    },
    /// Source bytes could not be read.
    #[error("ReadSource failed for `{module}`: {source}")]
    ReadSource {
        /// Canonical module identity when available.
        module: String,
        /// Filesystem error.
        #[source]
        source: std::io::Error,
    },
    /// Source is not UTF-8 ECMAScript text.
    #[error("ReadSource failed for `{module}`: source is not UTF-8")]
    InvalidUtf8 {
        /// Canonical module identity.
        module: String,
    },
    /// Oxc rejected the source as a module.
    #[error("ParseModule failed for `{module}`: {diagnostic}")]
    ParseModule {
        /// Canonical module identity.
        module: String,
        /// Parser diagnostics without source rewriting.
        diagnostic: String,
    },
    /// The selected file has CommonJS/script semantics, outside this ESM graph.
    #[error("ParseModule failed for `{module}`: CommonJS/script modules are not supported")]
    UnsupportedScriptModule {
        /// Canonical module identity.
        module: String,
    },
    /// A runtime-computed dynamic import has no deterministic graph identity.
    #[error("AnalyzeModule failed for `{module}`: non-literal dynamic import at byte {offset}")]
    NonLiteralDynamicImport {
        /// Canonical module identity.
        module: String,
        /// Byte offset of the dynamic import expression.
        offset: u32,
    },
}

impl ModuleGraphError {
    /// Exact failed stage.
    pub fn phase(&self) -> ModuleGraphPhase {
        match self {
            Self::Resolution { phase, .. } => *phase,
            Self::ReadSource { .. } | Self::InvalidUtf8 { .. } => ModuleGraphPhase::ReadSource,
            Self::ParseModule { .. } | Self::UnsupportedScriptModule { .. } => {
                ModuleGraphPhase::ParseModule
            }
            Self::NonLiteralDynamicImport { .. } => ModuleGraphPhase::AnalyzeModule,
        }
    }

    /// Failed graph construction never publishes a partial graph.
    pub fn terminal_state(&self) -> ModuleGraphTerminalState {
        ModuleGraphTerminalState::Failed
    }
}

/// Stateless deterministic graph preparer.
#[derive(Debug, Clone, Copy, Default)]
pub struct ModuleGraphBuilder;

impl ModuleGraphBuilder {
    /// Create a graph preparer.
    pub fn new() -> Self {
        Self
    }

    /// Prepare one explicit package-relative entry selected by a later LoadPlan.
    pub fn build_from_entry(
        &self,
        package: &PreparedPackage,
        package_root: impl AsRef<Path>,
        entry: &str,
    ) -> Result<PreparedModuleGraph, ModuleGraphError> {
        PackagePath::export(entry, "module graph entry")
            .map_err(|error| resolution_error(ModuleGraphPhase::ResolveEntry, entry, error))?;
        let root = std::fs::canonicalize(package_root.as_ref()).map_err(|error| {
            ModuleGraphError::Resolution {
                phase: ModuleGraphPhase::ResolveEntry,
                request: entry.to_owned(),
                diagnostic: error.to_string(),
            }
        })?;
        let (entry_id, entry_path) = resolve_entry(&root, entry)?;
        let mut pending = VecDeque::from([(entry_id.clone(), entry_path)]);
        let mut queued = BTreeSet::from([entry_id.clone()]);
        let mut modules = BTreeMap::new();
        let mut allocator = Allocator::default();

        while let Some((id, path)) = pending.pop_front() {
            let source = read_module_source(&path, &id)?;
            let (edges, internal_targets) =
                analyze_module(&allocator, &root, package.kind(), &id, &path, &source)?;
            allocator.reset();
            for (target, target_path) in internal_targets {
                if queued.insert(target.clone()) {
                    pending.push_back((target, target_path));
                }
            }
            modules.insert(
                id.clone(),
                PreparedModule {
                    id,
                    source_sha256: Sha256Digest::of(&source),
                    source,
                    edges,
                },
            );
        }

        let manifest_sha256 = package.identity().manifest_sha256();
        let graph_sha256 = graph_digest(package.name(), manifest_sha256, &entry_id, &modules);
        Ok(PreparedModuleGraph {
            package_name: package.name().to_owned(),
            manifest_sha256,
            entry: entry_id,
            modules,
            graph_sha256,
        })
    }

    /// Resolve one exact existing package subpath under an explicit condition
    /// set, then prepare its unchanged module graph.
    ///
    /// This stage deliberately does not implement wildcard subpath matching or
    /// dependency package lookup. A later resolver must provide those before
    /// invoking the graph builder.
    pub fn build_package_subpath<I, S>(
        &self,
        package: &PreparedPackage,
        package_root: impl AsRef<Path>,
        subpath: &str,
        conditions: I,
    ) -> Result<PreparedModuleGraph, ModuleGraphError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let conditions = conditions
            .into_iter()
            .map(|value| value.as_ref().to_owned())
            .collect::<BTreeSet<_>>();
        let entry = if package.exports().is_declared() {
            let Some(target) = package.exports().get(subpath) else {
                let diagnostic = if package
                    .exports()
                    .iter()
                    .any(|(candidate, _)| candidate.as_str().contains('*'))
                {
                    "no exact export; subpath pattern matching belongs to the package resolver"
                } else {
                    "package does not export this exact subpath"
                };
                return Err(ModuleGraphError::Resolution {
                    phase: ModuleGraphPhase::ResolveEntry,
                    request: subpath.to_owned(),
                    diagnostic: diagnostic.to_owned(),
                });
            };
            match select_export_target(target, &conditions) {
                TargetSelection::Selected(path) => path,
                TargetSelection::Blocked | TargetSelection::NoMatch => {
                    return Err(ModuleGraphError::Resolution {
                        phase: ModuleGraphPhase::ResolveEntry,
                        request: subpath.to_owned(),
                        diagnostic: "export is blocked or no declared condition matched".to_owned(),
                    });
                }
            }
        } else if subpath == "." {
            package
                .module_entry()
                .or_else(|| package.main_entry())
                .ok_or_else(|| ModuleGraphError::Resolution {
                    phase: ModuleGraphPhase::ResolveEntry,
                    request: subpath.to_owned(),
                    diagnostic: "package has no exports, module, or main entry".to_owned(),
                })?
        } else {
            return Err(ModuleGraphError::Resolution {
                phase: ModuleGraphPhase::ResolveEntry,
                request: subpath.to_owned(),
                diagnostic: "legacy fallback is available only for the package root".to_owned(),
            });
        };
        self.build_from_entry(package, package_root, entry.as_str())
    }
}

fn read_module_source(path: &Path, id: &ModuleId) -> Result<Vec<u8>, ModuleGraphError> {
    read_regular_file_bounded(path, MAX_MODULE_SOURCE_BYTES, SymlinkPolicy::NoFollow).map_err(
        |error| {
            let source = match error {
                BoundedReadError::Io { source, .. } => source,
                other => std::io::Error::new(std::io::ErrorKind::InvalidData, other.to_string()),
            };
            ModuleGraphError::ReadSource {
                module: id.0.clone(),
                source,
            }
        },
    )
}

enum TargetSelection<'a> {
    Selected(&'a PackagePath),
    Blocked,
    NoMatch,
}

fn select_export_target<'a>(
    target: &'a ExportTarget,
    conditions: &BTreeSet<String>,
) -> TargetSelection<'a> {
    match target {
        ExportTarget::Path(path) => TargetSelection::Selected(path),
        ExportTarget::Blocked => TargetSelection::Blocked,
        ExportTarget::Alternatives(targets) => {
            let mut saw_blocked = false;
            for target in targets {
                match select_export_target(target, conditions) {
                    TargetSelection::Selected(path) => return TargetSelection::Selected(path),
                    TargetSelection::Blocked => saw_blocked = true,
                    TargetSelection::NoMatch => {}
                }
            }
            if saw_blocked {
                TargetSelection::Blocked
            } else {
                TargetSelection::NoMatch
            }
        }
        ExportTarget::Conditions(branches) => {
            for branch in branches {
                if branch.name() == "default" || conditions.contains(branch.name()) {
                    match select_export_target(branch.target(), conditions) {
                        TargetSelection::NoMatch => continue,
                        other => return other,
                    }
                }
            }
            TargetSelection::NoMatch
        }
    }
}

type AnalyzedModule = (Vec<ModuleEdge>, Vec<(ModuleId, PathBuf)>);

fn analyze_module(
    allocator: &Allocator,
    root: &Path,
    package_kind: PackageKind,
    id: &ModuleId,
    path: &Path,
    source: &[u8],
) -> Result<AnalyzedModule, ModuleGraphError> {
    let text = std::str::from_utf8(source).map_err(|_| ModuleGraphError::InvalidUtf8 {
        module: id.0.clone(),
    })?;
    let mut source_type =
        SourceType::from_path(path).map_err(|error| ModuleGraphError::ParseModule {
            module: id.0.clone(),
            diagnostic: error.to_string(),
        })?;
    if matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("js" | "jsx")
    ) && package_kind != PackageKind::Module
    {
        source_type = source_type.with_script(true);
    }
    if source_type.is_script() {
        return Err(ModuleGraphError::UnsupportedScriptModule {
            module: id.0.clone(),
        });
    }
    let parsed = Parser::new(allocator, text, source_type).parse();
    if !parsed.errors.is_empty() {
        return Err(ModuleGraphError::ParseModule {
            module: id.0.clone(),
            diagnostic: parsed
                .errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; "),
        });
    }
    let lexer = ModuleLexer::new().build(&parsed.program);
    let mut edges = Vec::new();
    let mut internal_targets = Vec::new();
    for import in lexer.imports {
        if import.t {
            continue;
        }
        let kind = match import.d {
            ImportType::StaticImport | ImportType::ExportStar => ModuleEdgeKind::Static,
            ImportType::DynamicImport(_) => ModuleEdgeKind::Dynamic,
            ImportType::ImportMeta => continue,
        };
        let Some(specifier) = import.n.map(|value| value.to_string()) else {
            return Err(ModuleGraphError::NonLiteralDynamicImport {
                module: id.0.clone(),
                offset: import.ss,
            });
        };
        let target = if is_relative(&specifier) {
            let (target, resolved_path) = resolve_import(root, path, &specifier)?;
            internal_targets.push((target.clone(), resolved_path));
            ModuleTarget::Internal(target)
        } else {
            ModuleTarget::External(specifier.clone())
        };
        edges.push(ModuleEdge {
            kind,
            specifier,
            target,
        });
    }
    Ok((edges, internal_targets))
}

fn resolve_entry(root: &Path, entry: &str) -> Result<(ModuleId, PathBuf), ModuleGraphError> {
    let relative = join_slash_segments([entry]);
    let requested = root.join(relative);
    contain_path(root, requested, entry, ModuleGraphPhase::ResolveEntry)
}

fn resolve_import(
    root: &Path,
    importer: &Path,
    specifier: &str,
) -> Result<(ModuleId, PathBuf), ModuleGraphError> {
    if specifier.contains(['?', '#']) {
        return Err(ModuleGraphError::Resolution {
            phase: ModuleGraphPhase::ResolveImport,
            request: specifier.to_owned(),
            diagnostic: "query and fragment module identities are not supported".to_owned(),
        });
    }
    if has_forbidden_path_char(specifier) {
        return Err(ModuleGraphError::Resolution {
            phase: ModuleGraphPhase::ResolveImport,
            request: specifier.to_owned(),
            diagnostic: "import specifier contains unsafe path or control characters".to_owned(),
        });
    }
    let relative = join_slash_segments([specifier]);
    let requested = importer
        .parent()
        .expect("a contained module has a package parent")
        .join(relative);
    contain_path(root, requested, specifier, ModuleGraphPhase::ResolveImport)
}

fn contain_path(
    root: &Path,
    requested: PathBuf,
    request: &str,
    phase: ModuleGraphPhase,
) -> Result<(ModuleId, PathBuf), ModuleGraphError> {
    let nested_dependency = || ModuleGraphError::Resolution {
        phase,
        request: request.to_owned(),
        diagnostic: "nested dependencies are not package-owned module sources".to_owned(),
    };
    if confined_path_strip_prefix(&requested, root).is_some_and(|path| {
        path.components().any(|part| {
            part.as_os_str()
                .to_str()
                .is_some_and(|segment| segment.eq_ignore_ascii_case("node_modules"))
        })
    }) {
        return Err(nested_dependency());
    }
    let canonical =
        std::fs::canonicalize(&requested).map_err(|error| ModuleGraphError::Resolution {
            phase,
            request: request.to_owned(),
            diagnostic: error.to_string(),
        })?;
    let Some(relative) = confined_path_strip_prefix(&canonical, root) else {
        return Err(ModuleGraphError::Resolution {
            phase,
            request: request.to_owned(),
            diagnostic: "resolved path is not a file contained by the package root".to_owned(),
        });
    };
    if !std::fs::symlink_metadata(&canonical).is_ok_and(|meta| meta.is_file()) {
        return Err(ModuleGraphError::Resolution {
            phase,
            request: request.to_owned(),
            diagnostic: "resolved path is not a file contained by the package root".to_owned(),
        });
    }
    let parts = relative
        .components()
        .map(|part| part.as_os_str().to_str())
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| ModuleGraphError::Resolution {
            phase,
            request: request.to_owned(),
            diagnostic: "module path is not valid UTF-8".to_owned(),
        })?;
    if parts
        .iter()
        .any(|segment| segment.eq_ignore_ascii_case("node_modules"))
    {
        return Err(nested_dependency());
    }
    Ok((ModuleId(format!("./{}", parts.join("/"))), canonical))
}

fn is_relative(specifier: &str) -> bool {
    specifier == "."
        || specifier == ".."
        || specifier.starts_with("./")
        || specifier.starts_with("../")
}

fn resolution_error(
    phase: ModuleGraphPhase,
    request: &str,
    error: PackageError,
) -> ModuleGraphError {
    ModuleGraphError::Resolution {
        phase,
        request: request.to_owned(),
        diagnostic: error.to_string(),
    }
}

fn graph_digest(
    package_name: &str,
    manifest_sha256: Sha256Digest,
    entry: &ModuleId,
    modules: &BTreeMap<ModuleId, PreparedModule>,
) -> Sha256Digest {
    let mut digest = Sha256::new();
    let manifest_hex = manifest_sha256.to_hex_bytes();
    hash_field(&mut digest, b"cordis-package-module-graph-v1");
    hash_field(&mut digest, package_name.as_bytes());
    hash_field(&mut digest, &manifest_hex);
    hash_field(&mut digest, entry.as_str().as_bytes());
    hash_field(&mut digest, &(modules.len() as u64).to_be_bytes());
    for (id, module) in modules {
        let source_hex = module.source_sha256.to_hex_bytes();
        hash_field(&mut digest, b"module");
        hash_field(&mut digest, id.as_str().as_bytes());
        hash_field(&mut digest, &source_hex);
        hash_field(&mut digest, &(module.edges.len() as u64).to_be_bytes());
        for edge in &module.edges {
            hash_field(&mut digest, b"edge");
            hash_field(
                &mut digest,
                match edge.kind {
                    ModuleEdgeKind::Static => b"static",
                    ModuleEdgeKind::Dynamic => b"dynamic",
                },
            );
            hash_field(&mut digest, edge.specifier.as_bytes());
            match &edge.target {
                ModuleTarget::Internal(target) => {
                    hash_field(&mut digest, b"internal");
                    hash_field(&mut digest, target.as_str().as_bytes());
                }
                ModuleTarget::External(target) => {
                    hash_field(&mut digest, b"external");
                    hash_field(&mut digest, target.as_bytes());
                }
            }
        }
    }
    Sha256Digest(digest.finalize().into())
}

fn hash_field(digest: &mut Sha256, value: &[u8]) {
    digest.update((value.len() as u64).to_be_bytes());
    digest.update(value);
}

#[cfg(test)]
mod containment_tests {
    use super::*;

    #[test]
    fn relative_source_cannot_enter_nested_dependency_tree() {
        let root = Path::new("package");
        for segment in ["node_modules", "Node_Modules", "NODE_MODULES"] {
            let requested = root.join(format!("{segment}/dependency/index.js"));
            let error = contain_path(
                root,
                requested,
                &format!("./{segment}/dependency/index.js"),
                ModuleGraphPhase::ResolveImport,
            )
            .unwrap_err();
            assert!(
                matches!(error, ModuleGraphError::Resolution { diagnostic, .. }
                if diagnostic.contains("nested dependencies"))
            );
        }
    }
}
