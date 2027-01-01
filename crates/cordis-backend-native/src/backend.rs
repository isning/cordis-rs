//! [`RuntimeBackend`] implementation for native dynamic libraries (`stabby-v1` and `c-abi-v1`).

use std::path::Path;
use std::sync::Arc;

use cordis_core::{InjectSpec, Plugin as _, PreparedPlugin};
use cordis_foreign::{NativeAbiTable, StagedFileLease};
use cordis_loader::backend::{
    ArtifactProbe, BackendCapabilities, BackendLoadError, BackendLoadRequest, BoxFuture,
    RuntimeBackend, SandboxLevel,
};
use cordis_loader::plan::InjectEntry;

use crate::c_abi_executor::{CAbiDefinition, CAbiExecutor};
use crate::library_staging::{
    NativeUnloadPolicy, StagePolicy, stage_dynamic_library_bytes_lease, stage_dynamic_library_lease,
};
use crate::runtime_store::RuntimeStore;
use crate::stabby_executor::{StabbyExecutor, StabbyLoadOptions};

/// Native dynamic-library runtime backend supporting `stabby-v1` and `c-abi-v1` plugins.
///
/// Owns both unload policies, the default staging policy, and an optional shared
/// native [`RuntimeStore`] for preloaded runtime libraries.
#[derive(Clone)]
pub struct NativeBackend {
    stage_policy: StagePolicy,
    stabby_unload_policy: NativeUnloadPolicy,
    c_abi_unload_policy: NativeUnloadPolicy,
    runtime_store: Option<Arc<RuntimeStore>>,
    c_abi_executor: Arc<CAbiExecutor>,
    native_abi_table: Arc<NativeAbiTable>,
}

impl Default for NativeBackend {
    fn default() -> Self {
        Self {
            stage_policy: StagePolicy::StageCopy,
            stabby_unload_policy: NativeUnloadPolicy::RetainMapping,
            c_abi_unload_policy: NativeUnloadPolicy::RetainMapping,
            runtime_store: None,
            c_abi_executor: Arc::new(CAbiExecutor::new()),
            native_abi_table: Arc::new(NativeAbiTable::new()),
        }
    }
}

impl NativeBackend {
    /// Creates a new [`NativeBackend`] with default conservative settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the file staging policy applied when a request does not supply a staged lease.
    #[must_use]
    pub fn with_stage_policy(mut self, policy: StagePolicy) -> Self {
        self.stage_policy = policy;
        self
    }

    /// Sets the unload policy for `stabby-v1` dynamic libraries.
    #[must_use]
    pub fn with_stabby_unload_policy(mut self, policy: NativeUnloadPolicy) -> Self {
        self.stabby_unload_policy = policy;
        self
    }

    /// Sets the unload policy for `c-abi-v1` dynamic libraries.
    #[must_use]
    pub fn with_c_abi_unload_policy(mut self, policy: NativeUnloadPolicy) -> Self {
        self.c_abi_unload_policy = policy;
        self
    }

    /// Attaches an optional shared native [`RuntimeStore`] for preloaded runtime dependencies.
    #[must_use]
    pub fn with_runtime_store(mut self, store: Arc<RuntimeStore>) -> Self {
        self.runtime_store = Some(store);
        self
    }

    /// Returns the configured staging policy.
    #[must_use]
    pub fn stage_policy(&self) -> StagePolicy {
        self.stage_policy
    }

    /// Returns the configured `stabby-v1` unload policy.
    #[must_use]
    pub fn stabby_unload_policy(&self) -> NativeUnloadPolicy {
        self.stabby_unload_policy
    }

    /// Returns the configured `c-abi-v1` unload policy.
    #[must_use]
    pub fn c_abi_unload_policy(&self) -> NativeUnloadPolicy {
        self.c_abi_unload_policy
    }

    /// Returns the optional shared native [`RuntimeStore`].
    #[must_use]
    pub fn runtime_store(&self) -> Option<&Arc<RuntimeStore>> {
        self.runtime_store.as_ref()
    }

    /// Attaches a shared [`NativeAbiTable`] for dual-lane native endpoint registration.
    #[must_use]
    pub fn with_native_abi_table(mut self, table: Arc<NativeAbiTable>) -> Self {
        self.native_abi_table = table;
        self
    }

    /// Returns the shared [`NativeAbiTable`].
    #[must_use]
    pub fn native_abi_table(&self) -> &Arc<NativeAbiTable> {
        &self.native_abi_table
    }

    /// Returns the shared [`CAbiExecutor`] used for `c-abi-v1` plugins.
    #[must_use]
    pub fn c_abi_executor(&self) -> &Arc<CAbiExecutor> {
        &self.c_abi_executor
    }
}

use cordis_plugin_abi::{c_abi_v1, stabby_v1};
use object::read::macho::{MachOFatFile32, MachOFatFile64};
use object::{FileKind, Object, ObjectSymbol};

const MAX_NATIVE_PROBE_BYTES: u64 = 256 * 1024 * 1024;

fn scan_object_symbols(file: &object::File<'_>) -> (bool, bool) {
    let stabby_sym = std::str::from_utf8(stabby_v1::ENTRY_SYMBOL).unwrap_or("");
    let c_abi_sym = c_abi_v1::SYMBOL_ENTRY;
    let matches_symbol =
        |raw: &str, target: &str| raw == target || raw.strip_prefix('_') == Some(target);

    let mut has_stabby = false;
    let mut has_c_abi = false;

    if let Ok(exports) = file.exports() {
        for export in exports {
            if let Ok(name) = std::str::from_utf8(export.name()) {
                if matches_symbol(name, stabby_sym) {
                    has_stabby = true;
                } else if matches_symbol(name, c_abi_sym) {
                    has_c_abi = true;
                }
            }
        }
    }
    if !has_stabby && !has_c_abi {
        for sym in file.dynamic_symbols().chain(file.symbols()) {
            if !sym.is_definition() || !sym.is_global() {
                continue;
            }
            if let Ok(name) = sym.name() {
                if matches_symbol(name, stabby_sym) {
                    has_stabby = true;
                } else if matches_symbol(name, c_abi_sym) {
                    has_c_abi = true;
                }
            }
        }
    }

    (has_stabby, has_c_abi)
}

fn probe_fat_macho_arches<A: object::read::macho::FatArch>(
    path: &Path,
    bytes: &[u8],
    arches: &[A],
) -> Result<(bool, bool), BackendLoadError> {
    #[cfg(target_os = "macos")]
    {
        let host_arch = if cfg!(target_arch = "aarch64") {
            object::Architecture::Aarch64
        } else if cfg!(target_arch = "x86_64") {
            object::Architecture::X86_64
        } else {
            return Err(BackendLoadError::InvalidArtifact {
                backend: "native",
                detail: format!(
                    "unsupported macOS host architecture for Fat Mach-O `{}`: {}",
                    path.display(),
                    std::env::consts::ARCH
                ),
            });
        };
        let Some(arch) = arches.iter().find(|a| a.architecture() == host_arch) else {
            return Err(BackendLoadError::InvalidArtifact {
                backend: "native",
                detail: format!(
                    "Fat Mach-O `{}` has no slice matching host architecture {host_arch:?}",
                    path.display()
                ),
            });
        };
        let slice = arch.data(bytes).map_err(|err| BackendLoadError::InvalidArtifact {
            backend: "native",
            detail: format!("failed to extract Fat Mach-O slice `{}`: {err}", path.display()),
        })?;
        let file = object::File::parse(slice).map_err(|err| BackendLoadError::InvalidArtifact {
            backend: "native",
            detail: format!("failed to parse Mach-O slice `{}`: {err}", path.display()),
        })?;
        Ok(scan_object_symbols(&file))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut has_stabby = false;
        let mut has_c_abi = false;
        let mut parsed_slices = 0usize;
        let mut last_err: Option<String> = None;
        for arch in arches {
            let slice = match arch.data(bytes) {
                Ok(slice) => slice,
                Err(err) => {
                    last_err = Some(format!("failed to extract Fat Mach-O slice: {err}"));
                    continue;
                }
            };
            let file = match object::File::parse(slice) {
                Ok(file) => file,
                Err(err) => {
                    last_err = Some(format!("failed to parse Mach-O slice headers: {err}"));
                    continue;
                }
            };
            parsed_slices += 1;
            let (s_hit, c_hit) = scan_object_symbols(&file);
            has_stabby |= s_hit;
            has_c_abi |= c_hit;
        }
        if parsed_slices == 0 {
            return Err(BackendLoadError::InvalidArtifact {
                backend: "native",
                detail: last_err.unwrap_or_else(|| {
                    format!("Fat Mach-O `{}` contains zero valid slices", path.display())
                }),
            });
        }
        Ok((has_stabby, has_c_abi))
    }
}

fn detect_native_abi_from_path(path: &Path) -> Result<&'static str, BackendLoadError> {
    use std::io::Read as _;
    let file = std::fs::File::open(path).map_err(|err| BackendLoadError::Backend {
        backend: "native",
        source: Box::new(err),
    })?;
    let meta = file.metadata().map_err(|err| BackendLoadError::Backend {
        backend: "native",
        source: Box::new(err),
    })?;
    if !meta.is_file() || meta.len() > MAX_NATIVE_PROBE_BYTES {
        return Err(BackendLoadError::InvalidArtifact {
            backend: "native",
            detail: format!(
                "native artifact `{}` is not a regular file or exceeds {MAX_NATIVE_PROBE_BYTES} bytes",
                path.display()
            ),
        });
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_NATIVE_PROBE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| BackendLoadError::Backend {
            backend: "native",
            source: Box::new(err),
        })?;
    if bytes.len() as u64 > MAX_NATIVE_PROBE_BYTES {
        return Err(BackendLoadError::InvalidArtifact {
            backend: "native",
            detail: format!(
                "native artifact `{}` exceeds {MAX_NATIVE_PROBE_BYTES} bytes",
                path.display()
            ),
        });
    }
    let kind = FileKind::parse(bytes.as_slice()).map_err(|err| BackendLoadError::InvalidArtifact {
        backend: "native",
        detail: format!("failed to parse native binary headers `{}`: {err}", path.display()),
    })?;
    let (has_stabby, has_c_abi) = match kind {
        FileKind::MachOFat32 => {
            let fat = MachOFatFile32::parse(bytes.as_slice()).map_err(|err| {
                BackendLoadError::InvalidArtifact {
                    backend: "native",
                    detail: format!("failed to parse Fat Mach-O 32 `{}`: {err}", path.display()),
                }
            })?;
            probe_fat_macho_arches(path, &bytes, fat.arches())?
        }
        FileKind::MachOFat64 => {
            let fat = MachOFatFile64::parse(bytes.as_slice()).map_err(|err| {
                BackendLoadError::InvalidArtifact {
                    backend: "native",
                    detail: format!("failed to parse Fat Mach-O 64 `{}`: {err}", path.display()),
                }
            })?;
            probe_fat_macho_arches(path, &bytes, fat.arches())?
        }
        FileKind::Elf32
        | FileKind::Elf64
        | FileKind::MachO32
        | FileKind::MachO64
        | FileKind::Pe32
        | FileKind::Pe64 => {
            let obj = object::File::parse(bytes.as_slice()).map_err(|err| {
                BackendLoadError::InvalidArtifact {
                    backend: "native",
                    detail: format!("failed to parse native binary `{}`: {err}", path.display()),
                }
            })?;
            scan_object_symbols(&obj)
        }
        other => {
            return Err(BackendLoadError::InvalidArtifact {
                backend: "native",
                detail: format!(
                    "unsupported native binary object kind `{}`: {other:?}",
                    path.display()
                ),
            });
        }
    };
    if has_stabby {
        Ok("stabby-v1")
    } else if has_c_abi {
        Ok("c-abi-v1")
    } else {
        Err(BackendLoadError::InvalidArtifact {
            backend: "native",
            detail: format!(
                "native library `{}` exports neither stabby nor extern \"C\" Cordis entry symbols",
                path.display()
            ),
        })
    }
}

fn is_native_extension(ext: &str) -> bool {
    matches!(ext, "so" | "dylib" | "dll")
}

fn has_native_magic(bytes: &[u8]) -> bool {
    if bytes.len() < 4 {
        return false;
    }
    if bytes.starts_with(b"\x7fELF") || bytes.starts_with(b"MZ") {
        return true;
    }
    matches!(
        [bytes[0], bytes[1], bytes[2], bytes[3]],
        [0xfe, 0xed, 0xfa, 0xce]
            | [0xce, 0xfa, 0xed, 0xfe]
            | [0xfe, 0xed, 0xfa, 0xcf]
            | [0xcf, 0xfa, 0xed, 0xfe]
            | [0xca, 0xfe, 0xba, 0xbe]
            | [0xbe, 0xba, 0xfe, 0xca]
    )
}

fn build_inject_spec(entries: &[InjectEntry]) -> Result<InjectSpec, BackendLoadError> {
    let mut spec = InjectSpec::default();
    for entry in entries {
        match entry {
            InjectEntry::Required(name) | InjectEntry::Configured { service: name, .. } => {
                if name.trim().is_empty() {
                    return Err(BackendLoadError::InvalidArtifact {
                        backend: "native",
                        detail: "inject service name must not be empty".to_owned(),
                    });
                }
                spec = spec.require(name.clone());
            }
        }
    }
    Ok(spec)
}

fn resolve_lease(
    staged_lease: Option<Arc<StagedFileLease>>,
    display_path: Option<&Path>,
    verified_bytes: Option<&[u8]>,
    logical_key: &str,
    stage_policy: StagePolicy,
) -> Result<Arc<StagedFileLease>, BackendLoadError> {
    if let Some(lease) = staged_lease {
        return Ok(lease);
    }
    if let Some(bytes) = verified_bytes {
        let stem = logical_key.replace('/', "_");
        return stage_dynamic_library_bytes_lease(bytes, &stem).map_err(|err| {
            BackendLoadError::Backend {
                backend: "native",
                source: Box::new(err),
            }
        });
    }
    if let Some(path) = display_path {
        return stage_dynamic_library_lease(path, stage_policy).map_err(|err| {
            BackendLoadError::Backend {
                backend: "native",
                source: Box::new(err),
            }
        });
    }
    Err(BackendLoadError::InvalidArtifact {
        backend: "native",
        detail: "native backend requires a staged lease, verified bytes, or artifact path"
            .to_owned(),
    })
}

impl RuntimeBackend for NativeBackend {
    fn backend_id(&self) -> &'static str {
        "native"
    }

    fn live_instance_count(&self) -> usize {
        self.c_abi_executor.live_instance_count()
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            sandboxing: SandboxLevel::UnsandboxedNative,
            requires_staged_lease: true,
        }
    }

    fn supports_bundle_target(&self, target: &str, abi: &str) -> bool {
        target == "native" && matches!(abi, "stabby-v1" | "c-abi-v1")
    }

    fn matches(&self, probe: &ArtifactProbe<'_>) -> bool {
        if let Some((target, abi)) = probe.target_abi {
            return self.supports_bundle_target(target, abi);
        }
        if let Some(ext) = probe.extension
            && is_native_extension(ext)
        {
            return true;
        }
        has_native_magic(probe.header_bytes)
    }

    fn prepare<'a>(
        &'a self,
        req: BackendLoadRequest<'a>,
    ) -> BoxFuture<'a, Result<PreparedPlugin, BackendLoadError>> {
        let logical_key = req.logical_key.to_owned();
        let display_path = req.display_path.map(Path::to_path_buf);
        let staged_lease = req.staged_lease;
        let verified_bytes = req.verified_bytes.map(<[u8]>::to_vec);
        let target_abi = req.target_abi.map(|(t, a)| (t.to_owned(), a.to_owned()));
        let config = req.config;
        let inject = req.inject.to_vec();
        let authority = req.authority;
        let runtime_deps = req.runtime_deps.cloned();
        let _ = req.native_abi_table;
        let native_abi_table = Arc::clone(&self.native_abi_table);
        let stage_policy = self.stage_policy;
        let stabby_unload_policy = self.stabby_unload_policy;
        let c_abi_unload_policy = self.c_abi_unload_policy;
        let runtime_store = self.runtime_store.clone();
        let c_abi_executor = Arc::clone(&self.c_abi_executor);

        Box::pin(async move {
            if let Some((ref target, ref abi)) = target_abi
                && !(target == "native" && matches!(abi.as_str(), "stabby-v1" | "c-abi-v1"))
            {
                return Err(BackendLoadError::AbiMismatch {
                    backend: "native",
                    detail: format!("unsupported bundle target/abi `{target}`/`{abi}`"),
                });
            }

            let explicit_abi = target_abi.as_ref().map(|(_, a)| a.clone());

            let preloaded = match (runtime_deps.as_ref(), runtime_store.as_ref()) {
                (Some(deps), Some(store)) => {
                    let deps = deps.clone();
                    let store = Arc::clone(store);
                    Some(
                        tokio::task::spawn_blocking(move || store.preload(&deps))
                            .await
                            .map_err(|err| BackendLoadError::Backend {
                                backend: "native",
                                source: Box::new(err),
                            })?
                            .map_err(|err| BackendLoadError::Backend {
                                backend: "native",
                                source: Box::new(err),
                            })?,
                    )
                }
                (Some(_), None) => {
                    return Err(BackendLoadError::InvalidArtifact {
                        backend: "native",
                        detail: "artifact declares runtime_deps but no RuntimeStore is configured"
                            .to_owned(),
                    });
                }
                (None, _) => None,
            };

            let key_for_blocking = logical_key.clone();
            let path_for_blocking = display_path.clone();
            let (lease, abi) = tokio::task::spawn_blocking(move || -> Result<_, BackendLoadError> {
                let lease = resolve_lease(
                    staged_lease,
                    path_for_blocking.as_deref(),
                    verified_bytes.as_deref(),
                    &key_for_blocking,
                    stage_policy,
                )?;
                let abi = match explicit_abi {
                    Some(abi) => abi,
                    None => detect_native_abi_from_path(lease.path())?.to_owned(),
                };
                Ok((lease, abi))
            })
            .await
            .map_err(|err| BackendLoadError::Backend {
                backend: "native",
                source: Box::new(err),
            })??;

            if abi == "c-abi-v1" {
                let config_bytes = serde_json::to_vec(&config).map_err(|err| {
                    BackendLoadError::InvalidArtifact {
                        backend: "native",
                        detail: format!("failed to serialize plugin config: {err}"),
                    }
                })?;
                let loaded = tokio::task::spawn_blocking(move || {
                    CAbiExecutor::load_library_from_lease(lease, c_abi_unload_policy, preloaded)
                })
                .await
                .map_err(|err| BackendLoadError::Backend {
                    backend: "native",
                    source: Box::new(err),
                })?
                .map_err(|err| BackendLoadError::Backend {
                    backend: "native",
                    source: Box::new(err),
                })?;
                let mut def = CAbiDefinition::from_loaded(logical_key, loaded)
                    .with_config_bytes(config_bytes)
                    .with_authority(authority);
                if !inject.is_empty() {
                    def = def.with_inject(build_inject_spec(&inject)?);
                }
                let plugin = c_abi_executor.plugin(def.name.clone(), def.inject.clone());
                let input = plugin.prepare(def).map_err(|err| BackendLoadError::Backend {
                    backend: "native",
                    source: Box::new(err),
                })?;
                Ok(PreparedPlugin::from_input(plugin, input))
            } else {
                let opts = StabbyLoadOptions::new()
                    .with_unload_policy(stabby_unload_policy)
                    .with_preloaded_runtime(preloaded);
                let exec = tokio::task::spawn_blocking(move || {
                    StabbyExecutor::load_from_lease(lease, opts)
                })
                .await
                .map_err(|err| BackendLoadError::Backend {
                    backend: "native",
                    source: Box::new(err),
                })?
                .map_err(|err| BackendLoadError::Backend {
                    backend: "native",
                    source: Box::new(err),
                })?
                .with_native_abi_table(native_abi_table)
                .with_authority(authority);
                let exec = Arc::new(exec);
                let mut plugin = exec.as_plugin();
                if !inject.is_empty() {
                    let mut spec = build_inject_spec(&inject)?;
                    for name in exec.inject() {
                        spec = spec.require(name);
                    }
                    plugin = plugin.with_inject(spec);
                }
                drop(exec);
                let input = plugin.prepare(config).map_err(|err| BackendLoadError::Backend {
                    backend: "native",
                    source: Box::new(err),
                })?;
                Ok(PreparedPlugin::from_input(plugin, input))
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_backend_contract_metadata_and_matching() {
        let backend = NativeBackend::new();
        assert_eq!(backend.backend_id(), "native");
        assert_eq!(backend.capabilities().sandboxing, SandboxLevel::UnsandboxedNative);
        assert!(backend.capabilities().requires_staged_lease);
        assert!(backend.supports_bundle_target("native", "stabby-v1"));
        assert!(backend.supports_bundle_target("native", "c-abi-v1"));
        assert!(!backend.supports_bundle_target("wasm", "wasm-component-v1"));
        assert!(backend.matches(&ArtifactProbe {
            display_path: Some(Path::new("libfoo.so")),
            extension: Some("so"),
            target_abi: None,
            header_bytes: b"",
        }));
        assert!(backend.matches(&ArtifactProbe {
            display_path: None,
            extension: None,
            target_abi: None,
            header_bytes: b"\x7fELF\x02\x01\x01\x00",
        }));
        assert!(!backend.matches(&ArtifactProbe {
            display_path: Some(Path::new("plugin.wasm")),
            extension: Some("wasm"),
            target_abi: None,
            header_bytes: b"\x00asm\x01\x00\x00\x00",
        }));
    }
}
