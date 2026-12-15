//! Unified polyglot artifact detection and executor routing for [`crate::LoadPlan`].
//!
//! [`UnifiedArtifactResolver`] implements [`crate::PluginResolver`] to route
//! declarative Loader entries automatically across:
//! - static Rust plugin factories (`StaticFactory`),
//! - native `stabby` `cdylib` shared libraries (`StabbyCdylib`),
//! - minimal `extern "C"` native shared libraries (`CAbiCdylib`),
//! - Wasm Components targeting `cordis:plugin@0.2.0` (`WasmComponent`),
//! - C-symbol Core Wasm modules targeting `c_abi_v1` (`CoreWasmModule`), and
//! - JS/V8 packages via an injectable handler (`JsPackage`).

use std::collections::HashMap;
use std::error::Error;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cordis_core::{InjectSpec, Plugin, PreparedPlugin};
use cordis_executor::{
    CAbiDefinition, CAbiExecutor, CAbiUnloadPolicy, CodecId, NativeAbiTable, RuntimeDeps,
    RuntimeStore, StabbyExecutor, StabbyUnloadPolicy, StagedFileLease, WasmArtifactKind,
    WasmComponentDefinition, WasmtimeExecutor, detect_wasm_artifact_kind,
};
pub use cordis_js_quickjs::{
    JsExecutionTier, LazyV8DomainManager, QuickJsDefinition, QuickJsExecutor,
    V8CompatibilityDomain, detect_js_execution_tier,
};
use cordis_permissions::PermissionChecker;
use cordis_plugin_abi::c_abi_v1;
use cordis_plugin_abi::stabby_v1;
use cordis_plugin_sdk::permissions::ContainerDirs;
use object::read::macho::{MachOFatFile32, MachOFatFile64};
use object::{FileKind, Object, ObjectSymbol};
use parking_lot::RwLock;
use thiserror::Error;

use crate::bundle_routing::{
    BundleRoutingError, BundleSelectionPolicy, HostBundleManifest, MAX_BUNDLE_ARTIFACT_BYTES,
    open_regular_file_nofollow,
};
use crate::permissions_host::{
    HostPermissionStore, PermissionHostError, ensure_native_load_allowed_for,
};
use crate::plan::InjectEntry;
use crate::resolver::{PluginRequest, PluginResolver};

/// Detected execution lane for a plugin artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ArtifactKind {
    /// In-process statically compiled Rust plugin factory.
    StaticFactory,
    /// Native Rust `cdylib` verified by `stabby` runtime ABI canaries.
    StabbyCdylib,
    /// Native non-Rust `cdylib` implementing the minimal `extern "C"` ABI.
    CAbiCdylib,
    /// Wasm Component (`\0asm\x0d\x00\x01\x00`) targeting `cordis:plugin@0.2.0`.
    WasmComponent,
    /// Core Wasm module (`\0asm\x01\x00\x00\x00`) implementing `c_abi_v1`.
    CoreWasmModule,
    /// JavaScript / V8 package (`.js`, `.mjs`, `.cjs`, or `package.json` dir).
    JsPackage,
}

/// Structured error returned by [`detect_artifact_kind`] or
/// [`UnifiedArtifactResolver`].
#[derive(Debug, Error)]
pub enum ArtifactRoutingError {
    /// Filesystem read or metadata inspection failed.
    #[error("failed to inspect artifact `{path}`: {source}")]
    Io {
        /// Artifact path.
        path: PathBuf,
        /// Underlying OS I/O error.
        #[source]
        source: std::io::Error,
    },
    /// Native shared library did not export a recognized Cordis ABI symbol.
    #[error("native library `{path}` exports neither stabby nor extern \"C\" Cordis entry symbols")]
    UnknownNativeAbi {
        /// Shared library path.
        path: PathBuf,
    },
    /// Artifact path did not match any supported plugin format.
    #[error("unsupported plugin artifact format: `{path}`")]
    UnsupportedArtifact {
        /// Artifact path.
        path: PathBuf,
    },
    /// Wasm binary magic or structure validation failed.
    #[error("invalid Wasm artifact `{path}`: {message}")]
    WasmDetection {
        /// Wasm file path.
        path: PathBuf,
        /// Diagnostic message.
        message: String,
    },
    /// Creating or loading through `StabbyExecutor` failed.
    #[error("stabby plugin load failed for `{path}`: {message}")]
    StabbyLoad {
        /// Shared library path.
        path: PathBuf,
        /// Diagnostic message.
        message: String,
    },
    /// Loading through `CAbiExecutor` failed.
    #[error("C ABI plugin load failed for `{path}`: {message}")]
    CAbiLoad {
        /// Shared library path.
        path: PathBuf,
        /// Diagnostic message.
        message: String,
    },
    /// Loading through `WasmtimeExecutor` failed.
    #[error("Wasm plugin load failed for `{path}`: {message}")]
    WasmLoad {
        /// Wasm file path.
        path: PathBuf,
        /// Diagnostic message.
        message: String,
    },
    /// Initializing the shared Wasmtime engine failed.
    #[error("failed to initialize Wasmtime executor: {message}")]
    WasmEngineInit {
        /// Diagnostic message.
        message: String,
    },
    /// Encountered a JS package without a registered JS/V8 artifact handler.
    #[error("no JS/V8 handler registered for JS artifact `{path}`")]
    JsHandlerMissing {
        /// JS artifact path.
        path: PathBuf,
    },
    /// The registered JS/V8 artifact handler returned an error.
    #[error("JS plugin load failed for `{path}`: {message}")]
    JsLoad {
        /// JS artifact path.
        path: PathBuf,
        /// Diagnostic message.
        message: String,
    },
    /// A registered static Rust plugin factory returned an error.
    #[error("static plugin `{key}` preparation failed: {message}")]
    StaticFactory {
        /// Resolve key.
        key: String,
        /// Diagnostic message.
        message: String,
    },
    /// Parsing, validating, or SHA-256 verifying a `cordis.bundle.json` failed.
    #[error("bundle routing failed: {0}")]
    Bundle(#[from] BundleRoutingError),
    /// Compiling host permission policy for the resolved plugin failed.
    #[error("host permission policy failed: {0}")]
    Permission(#[from] PermissionHostError),
}

/// Inspect a filesystem artifact (file or directory) and classify its
/// [`ArtifactKind`] using file structure, magic bytes, and exported native
/// symbols.
pub fn detect_artifact_kind(path: &Path) -> Result<ArtifactKind, ArtifactRoutingError> {
    detect_artifact_kind_inner(path, false).map(|(kind, _)| kind)
}

fn detect_artifact_kind_inner(
    path: &Path,
    capture_bytes: bool,
) -> Result<(ArtifactKind, Option<Vec<u8>>), ArtifactRoutingError> {
    let link_meta = std::fs::symlink_metadata(path).map_err(|source| ArtifactRoutingError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    #[cfg(windows)]
    let is_reparse = {
        use std::os::windows::fs::MetadataExt as _;
        (link_meta.file_attributes() & 0x0400) != 0
    };
    #[cfg(not(windows))]
    let is_reparse = false;
    if link_meta.file_type().is_symlink() || is_reparse {
        return Err(ArtifactRoutingError::Io {
            path: path.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to follow symbolic link",
            ),
        });
    }

    if link_meta.is_dir() {
        let pkg_json = path.join("package.json");
        if let Ok(pkg_file) = open_regular_file_nofollow(&pkg_json)
            && pkg_file.metadata().is_ok_and(|m| m.is_file())
        {
            return Ok((ArtifactKind::JsPackage, None));
        }
        return Err(ArtifactRoutingError::UnsupportedArtifact {
            path: path.to_path_buf(),
        });
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());

    let mut header = [0u8; 64];
    let mut file = open_regular_file_nofollow(path).map_err(|source| ArtifactRoutingError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let meta = file.metadata().map_err(|source| ArtifactRoutingError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !meta.is_file() {
        return Err(ArtifactRoutingError::UnsupportedArtifact {
            path: path.to_path_buf(),
        });
    }
    let mut read_len = 0usize;
    while read_len < header.len() {
        let n = file.read(&mut header[read_len..]).map_err(|source| ArtifactRoutingError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if n == 0 {
            break;
        }
        read_len += n;
    }

    // 1. Check Wasm magic (`\0asm`) before any extension-based fallback.
    if read_len >= 4 && &header[..4] == b"\0asm" {
        let kind = detect_wasm_artifact_kind(&header[..read_len]).map_err(|err| {
            ArtifactRoutingError::WasmDetection {
                path: path.to_path_buf(),
                message: err.to_string(),
            }
        })?;
        let artifact_kind = match kind {
            WasmArtifactKind::Component => ArtifactKind::WasmComponent,
            WasmArtifactKind::CoreModule => ArtifactKind::CoreWasmModule,
        };
        if !capture_bytes {
            return Ok((artifact_kind, None));
        }
        if meta.len() > MAX_BUNDLE_ARTIFACT_BYTES {
            return Err(ArtifactRoutingError::WasmLoad {
                path: path.to_path_buf(),
                message: format!(
                    "Wasm artifact exceeds maximum size of {MAX_BUNDLE_ARTIFACT_BYTES} bytes"
                ),
            });
        }
        let mut bytes = Vec::with_capacity(
            usize::try_from(meta.len()).unwrap_or(read_len).max(read_len),
        );
        bytes.extend_from_slice(&header[..read_len]);
        let remaining_cap = MAX_BUNDLE_ARTIFACT_BYTES
            .saturating_sub(read_len as u64)
            .saturating_add(1);
        file.take(remaining_cap)
            .read_to_end(&mut bytes)
            .map_err(|source| ArtifactRoutingError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        if bytes.len() as u64 > MAX_BUNDLE_ARTIFACT_BYTES {
            return Err(ArtifactRoutingError::WasmLoad {
                path: path.to_path_buf(),
                message: format!(
                    "Wasm artifact exceeds maximum size of {MAX_BUNDLE_ARTIFACT_BYTES} bytes"
                ),
            });
        }
        return Ok((artifact_kind, Some(bytes)));
    }

    // 2. Check native binary magic or native library extension (verifying 0xCAFEBABE via `object`,
    //    and validating the full PE signature at `e_lfanew` so JS files starting with `MZ` are not
    //    misclassified as PE binaries).
    let is_native_ext = matches!(ext.as_deref(), Some("so" | "dylib" | "dll"));
    let is_pe = is_pe_magic_in_open_file(&mut file, &header[..read_len], meta.len());
    if is_native_ext || is_elf_or_macho_magic(&header[..read_len]) || is_pe {
        return probe_native_library_kind_open(path, &mut file, &meta, capture_bytes);
    }

    // 3. Fall back to JS extension matching only after binary magic checks.
    if matches!(ext.as_deref(), Some("js" | "mjs" | "cjs")) {
        return Ok((ArtifactKind::JsPackage, None));
    }

    Err(ArtifactRoutingError::UnsupportedArtifact {
        path: path.to_path_buf(),
    })
}

fn is_elf_or_macho_magic(bytes: &[u8]) -> bool {
    if bytes.len() >= 4 {
        let m = &bytes[..4];
        if m == b"\x7fELF"
            || m == [0xfe, 0xed, 0xfa, 0xce]
            || m == [0xfe, 0xed, 0xfa, 0xcf]
            || m == [0xce, 0xfa, 0xed, 0xfe]
            || m == [0xcf, 0xfa, 0xed, 0xfe]
            || m == [0xca, 0xfe, 0xba, 0xbe]
            || m == [0xca, 0xfe, 0xba, 0xbf]
            || m == [0xbe, 0xba, 0xfe, 0xca]
            || m == [0xbf, 0xba, 0xfe, 0xca]
        {
            return true;
        }
    }
    false
}

fn is_pe_magic_bytes(bytes: &[u8]) -> bool {
    if bytes.len() < 64 || &bytes[..2] != b"MZ" {
        return false;
    }
    let pe_offset = u32::from_le_bytes([bytes[0x3c], bytes[0x3d], bytes[0x3e], bytes[0x3f]]) as usize;
    pe_offset
        .checked_add(4)
        .is_some_and(|end| bytes.get(pe_offset..end) == Some(b"PE\0\0"))
}

fn is_pe_magic_in_open_file(file: &mut std::fs::File, header: &[u8], file_len: u64) -> bool {
    if header.len() < 64 || &header[..2] != b"MZ" {
        return false;
    }
    let pe_offset =
        u32::from_le_bytes([header[0x3c], header[0x3d], header[0x3e], header[0x3f]]) as u64;
    if pe_offset.checked_add(4).is_none_or(|end| end > file_len) {
        return false;
    }
    if pe_offset + 4 <= header.len() as u64 {
        let off = pe_offset as usize;
        return &header[off..off + 4] == b"PE\0\0";
    }
    if file.seek(SeekFrom::Start(pe_offset)).is_err() {
        return false;
    }
    let mut sig = [0u8; 4];
    file.read_exact(&mut sig).is_ok() && &sig == b"PE\0\0"
}

fn is_native_binary_magic(bytes: &[u8]) -> bool {
    is_elf_or_macho_magic(bytes) || is_pe_magic_bytes(bytes)
}

/// Classify an artifact directly from already-verified in-memory bytes (avoiding TOCTOU re-reads).
pub fn detect_artifact_kind_from_bytes(
    path_hint: &Path,
    bytes: &[u8],
) -> Result<ArtifactKind, ArtifactRoutingError> {
    let ext = path_hint
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());

    // 1. Check Wasm magic (`\0asm`) before any extension-based fallback.
    if bytes.len() >= 4 && &bytes[..4] == b"\0asm" {
        let kind = detect_wasm_artifact_kind(bytes).map_err(|err| {
            ArtifactRoutingError::WasmDetection {
                path: path_hint.to_path_buf(),
                message: err.to_string(),
            }
        })?;
        return Ok(match kind {
            WasmArtifactKind::Component => ArtifactKind::WasmComponent,
            WasmArtifactKind::CoreModule => ArtifactKind::CoreWasmModule,
        });
    }

    // 2. Check native binary magic or native library extension (verifying 0xCAFEBABE via `object`,
    //    and validating the PE header signature at `e_lfanew`).
    let is_native_ext = matches!(ext.as_deref(), Some("so" | "dylib" | "dll"));
    if is_native_ext || is_native_binary_magic(bytes) {
        return probe_native_library_kind_bytes(path_hint, bytes);
    }

    // 3. Fall back to JS extension matching only after binary magic checks.
    if matches!(ext.as_deref(), Some("js" | "mjs" | "cjs")) {
        return Ok(ArtifactKind::JsPackage);
    }

    Err(ArtifactRoutingError::UnsupportedArtifact {
        path: path_hint.to_path_buf(),
    })
}

/// Verifies that a bundle manifest's declared `target` and `abi` match the detected binary
/// [`ArtifactKind`] (preventing target-spoofing attacks).
pub fn validate_bundle_target_matches_kind(
    target: &str,
    abi: &str,
    kind: ArtifactKind,
    path: &Path,
) -> Result<(), ArtifactRoutingError> {
    let target_lower = target.to_ascii_lowercase();
    let abi_lower = abi.to_ascii_lowercase();
    let expected_ok = match (target_lower.as_str(), abi_lower.as_str()) {
        ("wasm", "wasm-component-v1") => matches!(kind, ArtifactKind::WasmComponent),
        ("wasm", "core-wasm-v1") => matches!(kind, ArtifactKind::CoreWasmModule),
        ("native", "stabby-v1") => matches!(kind, ArtifactKind::StabbyCdylib),
        ("native", "c-abi-v1") => matches!(kind, ArtifactKind::CAbiCdylib),
        (t, _) if t.starts_with("js") || t.starts_with("node") || t.starts_with("v8") => {
            matches!(kind, ArtifactKind::JsPackage)
        }
        _ => false,
    };
    if !expected_ok {
        return Err(ArtifactRoutingError::Bundle(
            BundleRoutingError::Invalid(format!(
                "bundle target `{target}` / abi `{abi}` does not match detected artifact kind `{kind:?}` for `{}`",
                path.display()
            )),
        ));
    }
    Ok(())
}

/// RAII guard for a native shared library staged in an exclusive `0o700`
/// temporary directory via `tempfile::TempDir`.
/// Automatically deletes both the file and directory on drop once the
/// downstream executor has staged its own private copy (or if loading fails).
pub(crate) struct StagedNativeArtifact {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl StagedNativeArtifact {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

pub(crate) fn stage_verified_native_bytes(
    bytes: &[u8],
    original_path: &Path,
) -> Result<StagedNativeArtifact, ArtifactRoutingError> {
    use std::io::Write as _;

    let dir = tempfile::Builder::new()
        .prefix("cordis-verified-native-")
        .tempdir()
        .map_err(|source| ArtifactRoutingError::Io {
            path: std::env::temp_dir(),
            source,
        })?;
    let ext = original_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or(std::env::consts::DLL_EXTENSION);
    let staged_path = dir.path().join(format!("verified.{ext}"));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(&staged_path)
        .map_err(|source| ArtifactRoutingError::Io {
            path: staged_path.clone(),
            source,
        })?;
    f.write_all(bytes)
        .and_then(|()| f.sync_all())
        .map_err(|source| ArtifactRoutingError::Io {
            path: staged_path.clone(),
            source,
        })?;
    Ok(StagedNativeArtifact {
        _dir: dir,
        path: staged_path,
    })
}

const MAX_NATIVE_PROBE_BYTES: u64 = 256 * 1024 * 1024;

fn probe_native_library_kind_open(
    path: &Path,
    file: &mut std::fs::File,
    meta: &std::fs::Metadata,
    capture_bytes: bool,
) -> Result<(ArtifactKind, Option<Vec<u8>>), ArtifactRoutingError> {
    // Parse exported symbols statically via `object` from the already-opened descriptor without
    // calling `dlopen` / `dlclose`, so untrusted guest `.init_array` constructors never execute
    // during classification and OS dynamic-loader mappings are never prematurely unloaded.
    if !meta.is_file() || meta.len() > MAX_NATIVE_PROBE_BYTES {
        return Err(ArtifactRoutingError::CAbiLoad {
            path: path.to_path_buf(),
            message: format!(
                "native artifact is not a regular file or exceeds {MAX_NATIVE_PROBE_BYTES} bytes"
            ),
        });
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|source| ArtifactRoutingError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let mut bytes = Vec::new();
    file.take(MAX_NATIVE_PROBE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| ArtifactRoutingError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if bytes.len() as u64 > MAX_NATIVE_PROBE_BYTES {
        return Err(ArtifactRoutingError::CAbiLoad {
            path: path.to_path_buf(),
            message: format!("native artifact exceeds {MAX_NATIVE_PROBE_BYTES} bytes"),
        });
    }
    let kind = probe_native_library_kind_bytes(path, &bytes)?;
    Ok((kind, capture_bytes.then_some(bytes)))
}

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

fn probe_native_library_kind_bytes(
    path: &Path,
    bytes: &[u8],
) -> Result<ArtifactKind, ArtifactRoutingError> {
    // Dispatch on `FileKind::parse` so Universal/Fat Mach-O `.dylib` binaries are inspected via
    // `MachOFatFile32`/`MachOFatFile64` while non-Mach-O files sharing `0xCAFEBABE` (e.g. Java
    // `.class` bytecode) are rejected.
    let kind = FileKind::parse(bytes).map_err(|err| ArtifactRoutingError::CAbiLoad {
        path: path.to_path_buf(),
        message: format!("failed to parse native binary headers: {err}"),
    })?;

    let (has_stabby, has_c_abi) = match kind {
        FileKind::MachOFat32 => {
            let fat = MachOFatFile32::parse(bytes).map_err(|err| ArtifactRoutingError::CAbiLoad {
                path: path.to_path_buf(),
                message: format!("failed to parse Fat Mach-O 32-bit headers: {err}"),
            })?;
            probe_fat_macho_arches(path, bytes, fat.arches())?
        }
        FileKind::MachOFat64 => {
            let fat = MachOFatFile64::parse(bytes).map_err(|err| ArtifactRoutingError::CAbiLoad {
                path: path.to_path_buf(),
                message: format!("failed to parse Fat Mach-O 64-bit headers: {err}"),
            })?;
            probe_fat_macho_arches(path, bytes, fat.arches())?
        }
        FileKind::Elf32
        | FileKind::Elf64
        | FileKind::MachO32
        | FileKind::MachO64
        | FileKind::Pe32
        | FileKind::Pe64 => {
            let file =
                object::File::parse(bytes).map_err(|err| ArtifactRoutingError::CAbiLoad {
                    path: path.to_path_buf(),
                    message: format!("failed to parse native binary headers: {err}"),
                })?;
            scan_object_symbols(&file)
        }
        other => {
            return Err(ArtifactRoutingError::CAbiLoad {
                path: path.to_path_buf(),
                message: format!("unsupported native binary object kind: {other:?}"),
            });
        }
    };

    if has_stabby {
        return Ok(ArtifactKind::StabbyCdylib);
    }
    if has_c_abi {
        return Ok(ArtifactKind::CAbiCdylib);
    }

    Err(ArtifactRoutingError::UnknownNativeAbi {
        path: path.to_path_buf(),
    })
}

fn probe_fat_macho_arches<A: object::read::macho::FatArch>(
    path: &Path,
    bytes: &[u8],
    arches: &[A],
) -> Result<(bool, bool), ArtifactRoutingError> {
    #[cfg(target_os = "macos")]
    {
        let host_arch = if cfg!(target_arch = "aarch64") {
            object::Architecture::Aarch64
        } else if cfg!(target_arch = "x86_64") {
            object::Architecture::X86_64
        } else {
            return Err(ArtifactRoutingError::CAbiLoad {
                path: path.to_path_buf(),
                message: format!(
                    "unsupported macOS host architecture for Fat Mach-O probing: {}",
                    std::env::consts::ARCH
                ),
            });
        };
        let Some(arch) = arches.iter().find(|a| a.architecture() == host_arch) else {
            return Err(ArtifactRoutingError::CAbiLoad {
                path: path.to_path_buf(),
                message: format!(
                    "Fat Mach-O binary has no slice matching host architecture {host_arch:?}"
                ),
            });
        };
        let slice = arch.data(bytes).map_err(|err| ArtifactRoutingError::CAbiLoad {
            path: path.to_path_buf(),
            message: format!("failed to extract host Fat Mach-O slice: {err}"),
        })?;
        let file = object::File::parse(slice).map_err(|err| ArtifactRoutingError::CAbiLoad {
            path: path.to_path_buf(),
            message: format!("failed to parse host Mach-O slice headers: {err}"),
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
                Ok(s) => s,
                Err(err) => {
                    last_err = Some(format!("failed to extract Fat Mach-O slice: {err}"));
                    continue;
                }
            };
            let file = match object::File::parse(slice) {
                Ok(f) => f,
                Err(err) => {
                    last_err = Some(format!("failed to parse Mach-O slice headers: {err}"));
                    continue;
                }
            };
            parsed_slices += 1;
            let (s, c) = scan_object_symbols(&file);
            has_stabby |= s;
            has_c_abi |= c;
        }
        if parsed_slices == 0 {
            return Err(ArtifactRoutingError::CAbiLoad {
                path: path.to_path_buf(),
                message: last_err
                    .unwrap_or_else(|| "Fat Mach-O binary contains no parseable slices".to_owned()),
            });
        }
        Ok((has_stabby, has_c_abi))
    }
}

type StaticFactoryFn =
    dyn Fn(PluginRequest<'_>) -> Result<PreparedPlugin, Box<dyn Error + Send + Sync>> + Send + Sync;
type JsArtifactHandlerFn = dyn Fn(&Path, PluginRequest<'_>) -> Result<PreparedPlugin, Box<dyn Error + Send + Sync>>
    + Send
    + Sync;
type V8ArtifactHandlerFn = dyn Fn(
        Arc<V8CompatibilityDomain>,
        &Path,
        PluginRequest<'_>,
    ) -> Result<PreparedPlugin, Box<dyn Error + Send + Sync>>
    + Send
    + Sync;

/// Unified [`PluginResolver`] that routes declarative Loader plan entries to
/// static Rust factories, `StabbyExecutor`, `CAbiExecutor`, `WasmtimeExecutor`
/// (both Wasm Components and Core Wasm modules), and an optional JS/V8 handler.
pub struct UnifiedArtifactResolver {
    static_factories: RwLock<HashMap<String, Arc<StaticFactoryFn>>>,
    artifact_paths: RwLock<HashMap<String, PathBuf>>,
    artifact_checkers: RwLock<HashMap<String, Arc<PermissionChecker>>>,
    artifact_plugin_ids: RwLock<HashMap<String, String>>,
    artifact_target_abis: RwLock<HashMap<String, (String, String)>>,
    native_abi_table: Arc<NativeAbiTable>,
    c_abi_executor: Arc<CAbiExecutor>,
    wasm_executor: Arc<WasmtimeExecutor>,
    quickjs_executor: Arc<QuickJsExecutor>,
    v8_domain_manager: Arc<LazyV8DomainManager>,
    js_handler: RwLock<Option<Arc<JsArtifactHandlerFn>>>,
    v8_js_handler: RwLock<Option<Arc<V8ArtifactHandlerFn>>>,
    stabby_unload_policy: StabbyUnloadPolicy,
    c_abi_unload_policy: CAbiUnloadPolicy,
    bundle_policy: RwLock<BundleSelectionPolicy>,
    permission_config: RwLock<Option<PermissionStoreConfig>>,
    runtime_store: RwLock<Option<Arc<RuntimeStore>>>,
}

type PermissionStoreConfig = (Arc<RwLock<HostPermissionStore>>, PathBuf);

impl UnifiedArtifactResolver {
    /// Construct a new unified resolver with shared `NativeAbiTable`,
    /// `CAbiExecutor`, and `WasmtimeExecutor` instances.
    pub fn new() -> Result<Self, ArtifactRoutingError> {
        let wasm_executor = WasmtimeExecutor::new().map_err(|err| {
            ArtifactRoutingError::WasmEngineInit {
                message: err.to_string(),
            }
        })?;
        Ok(Self {
            static_factories: RwLock::new(HashMap::new()),
            artifact_paths: RwLock::new(HashMap::new()),
            artifact_checkers: RwLock::new(HashMap::new()),
            artifact_plugin_ids: RwLock::new(HashMap::new()),
            artifact_target_abis: RwLock::new(HashMap::new()),
            native_abi_table: Arc::new(NativeAbiTable::new()),
            c_abi_executor: Arc::new(CAbiExecutor::new()),
            wasm_executor: Arc::new(wasm_executor),
            quickjs_executor: Arc::new(QuickJsExecutor::new()),
            v8_domain_manager: Arc::new(LazyV8DomainManager::new()),
            js_handler: RwLock::new(None),
            v8_js_handler: RwLock::new(None),
            stabby_unload_policy: StabbyUnloadPolicy::RetainMapping,
            c_abi_unload_policy: CAbiUnloadPolicy::RetainMapping,
            bundle_policy: RwLock::new(BundleSelectionPolicy::PreferWasm),
            permission_config: RwLock::new(None),
            runtime_store: RwLock::new(None),
        })
    }

    /// Attach a hash-addressed [`RuntimeStore`] for `runtime_deps` preloading before native `dlopen`.
    #[must_use]
    pub fn with_runtime_store(self, store: Arc<RuntimeStore>) -> Self {
        *self.runtime_store.write() = Some(store);
        self
    }

    /// Return the configured [`RuntimeStore`], if any.
    pub fn runtime_store(&self) -> Option<Arc<RuntimeStore>> {
        self.runtime_store.read().clone()
    }

    /// Override the multi-target `cordis.bundle.json` selection preference (`PreferWasm` vs `PreferNative`).
    #[must_use]
    pub fn with_bundle_policy(self, policy: BundleSelectionPolicy) -> Self {
        self.set_bundle_policy(policy);
        self
    }

    /// Updates the multi-target `cordis.bundle.json` selection preference in place.
    pub fn set_bundle_policy(&self, policy: BundleSelectionPolicy) {
        *self.bundle_policy.write() = policy;
    }

    /// Attach a [`HostPermissionStore`] and container root so resolved plugins receive
    /// compiled sandbox [`cordis_permissions::PermissionChecker`] grants and native-load policy
    /// enforcement automatically.
    #[must_use]
    pub fn with_permission_store(
        self,
        store: Arc<RwLock<HostPermissionStore>>,
        container_root: impl Into<PathBuf>,
    ) -> Self {
        self.set_permission_store(store, container_root);
        self
    }

    /// Updates the attached [`HostPermissionStore`] and container root in place.
    pub fn set_permission_store(
        &self,
        store: Arc<RwLock<HostPermissionStore>>,
        container_root: impl Into<PathBuf>,
    ) {
        *self.permission_config.write() = Some((store, container_root.into()));
    }

    /// Override the unload policy applied to loaded `stabby` shared libraries.
    #[must_use]
    pub fn with_stabby_unload_policy(mut self, policy: StabbyUnloadPolicy) -> Self {
        self.stabby_unload_policy = policy;
        self
    }

    /// Override the unload policy applied to loaded `extern "C"` shared
    /// libraries.
    #[must_use]
    pub fn with_c_abi_unload_policy(mut self, policy: CAbiUnloadPolicy) -> Self {
        self.c_abi_unload_policy = policy;
        self
    }

    /// Register a statically compiled Rust plugin factory under `key`.
    pub fn register_static<F, E>(&self, key: impl Into<String>, factory: F)
    where
        F: Fn(PluginRequest<'_>) -> Result<PreparedPlugin, E> + Send + Sync + 'static,
        E: Error + Send + Sync + 'static,
    {
        self.static_factories.write().insert(
            key.into(),
            Arc::new(move |req| factory(req).map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>)),
        );
    }

    /// Map a logical Loader resolve `key` to an artifact path (`.so`, `.wasm`,
    /// `.js`, or package directory).
    pub fn register_artifact_path(&self, key: impl Into<String>, path: impl AsRef<Path>) {
        self.artifact_paths
            .write()
            .insert(key.into(), path.as_ref().to_path_buf());
    }

    /// Removes a previously registered artifact path mapping for `key`.
    pub(crate) fn unregister_artifact_path(&self, key: &str) {
        self.artifact_paths.write().remove(key);
    }

    pub(crate) fn register_permission_checker(
        &self,
        key: impl Into<String>,
        checker: Option<Arc<PermissionChecker>>,
    ) {
        let key = key.into();
        let mut map = self.artifact_checkers.write();
        match checker {
            Some(c) => {
                map.insert(key, c);
            }
            None => {
                map.remove(&key);
            }
        }
    }

    pub(crate) fn register_plugin_id(&self, key: impl Into<String>, plugin_id: Option<String>) {
        let key = key.into();
        let mut map = self.artifact_plugin_ids.write();
        match plugin_id {
            Some(id) => {
                map.insert(key, id);
            }
            None => {
                map.remove(&key);
            }
        }
    }

    pub(crate) fn register_target_abi(
        &self,
        key: impl Into<String>,
        target_abi: (String, String),
    ) {
        self.artifact_target_abis
            .write()
            .insert(key.into(), target_abi);
    }

    pub(crate) fn unregister_target_abi(&self, key: &str) {
        self.artifact_target_abis.write().remove(key);
    }

    /// Register a custom JS artifact handler override invoked whenever a
    /// `.js`/`.mjs`/`.cjs` file or `package.json` directory is resolved.
    pub fn register_js_handler<F, E>(&self, handler: F)
    where
        F: Fn(&Path, PluginRequest<'_>) -> Result<PreparedPlugin, E> + Send + Sync + 'static,
        E: Error + Send + Sync + 'static,
    {
        *self.js_handler.write() = Some(Arc::new(move |path, req| {
            handler(path, req).map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>)
        }));
    }

    /// Register a Tier 2 Node/`WebT059`/V8 compatibility handler invoked lazily
    /// with the host's singleton [`V8CompatibilityDomain`] whenever a plugin
    /// explicitly declares V8/Node compatibility.
    pub fn register_v8_handler<F, E>(&self, handler: F)
    where
        F: Fn(Arc<V8CompatibilityDomain>, &Path, PluginRequest<'_>) -> Result<PreparedPlugin, E>
            + Send
            + Sync
            + 'static,
        E: Error + Send + Sync + 'static,
    {
        *self.v8_js_handler.write() = Some(Arc::new(move |domain, path, req| {
            handler(domain, path, req).map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>)
        }));
    }

    /// Return the default Tier 1 low-footprint [`QuickJsExecutor`].
    pub fn quickjs_executor(&self) -> &Arc<QuickJsExecutor> {
        &self.quickjs_executor
    }

    /// Return the lazy singleton Tier 2 [`LazyV8DomainManager`].
    pub fn v8_domain_manager(&self) -> &Arc<LazyV8DomainManager> {
        &self.v8_domain_manager
    }

    /// Return the shared zero-serialization [`NativeAbiTable`].
    pub fn native_abi_table(&self) -> &Arc<NativeAbiTable> {
        &self.native_abi_table
    }

    /// Return the shared [`CAbiExecutor`].
    pub fn c_abi_executor(&self) -> &Arc<CAbiExecutor> {
        &self.c_abi_executor
    }

    /// Return the shared [`WasmtimeExecutor`].
    pub fn wasm_executor(&self) -> &Arc<WasmtimeExecutor> {
        &self.wasm_executor
    }

    /// Total live foreign instances/stores currently held across dynamic
    /// executors (`WasmtimeExecutor` + `CAbiExecutor`).
    pub fn live_foreign_count(&self) -> usize {
        self.wasm_executor.live_store_count()
            + self.c_abi_executor.live_instance_count()
            + self.quickjs_executor.live_instance_count()
    }

    fn resolve_artifact_path(&self, request: &PluginRequest<'_>) -> Option<PathBuf> {
        let key = request.resolve_key();
        if let Some(mapped) = self.artifact_paths.read().get(key) {
            return Some(mapped.clone());
        }
        if let Some(path_str) = request
            .config()
            .get("artifact")
            .or_else(|| request.config().get("path"))
            .and_then(|v| v.as_str())
        {
            return Some(PathBuf::from(path_str));
        }
        let direct = Path::new(key);
        if direct.exists() {
            return Some(direct.to_path_buf());
        }
        None
    }

    fn build_inject_spec(entries: &[InjectEntry]) -> InjectSpec {
        let mut spec = InjectSpec::none();
        for entry in entries {
            match entry {
                InjectEntry::Required(name) | InjectEntry::Configured { service: name, .. } => {
                    spec = spec.require(name.clone());
                }
            }
        }
        spec
    }

}

impl PluginResolver for UnifiedArtifactResolver {
    type Error = ArtifactRoutingError;

    fn resolve(
        &self,
        request: PluginRequest<'_>,
    ) -> Result<Option<PreparedPlugin>, Self::Error> {
        let key = request.resolve_key().to_owned();

        // 1. Static Rust factory takes precedence when explicitly registered.
        if let Some(factory) = self.static_factories.read().get(&key).cloned() {
            let prepared =
                factory(request).map_err(|err| ArtifactRoutingError::StaticFactory {
                    key,
                    message: err.to_string(),
                })?;
            return Ok(Some(prepared));
        }

        // 2. Locate dynamic artifact path (registered alias, config.artifact, or direct path).
        let Some(raw_path) = self.resolve_artifact_path(&request) else {
            return Ok(None);
        };

        // 2b. Transparently unwrap `cordis.bundle.json` (or bundle directory), verifying SHA-256
        //     and compiling host permission grants when a permission store is configured.
        let mut compiled_checker = self.artifact_checkers.read().get(&key).cloned();
        let mut verified_bytes: Option<Vec<u8>> = None;
        let selected_target_abi: Option<(String, String)>;
        let mut bundle_plugin_id: Option<String> = None;
        let mut selected_runtime_deps: Option<RuntimeDeps> = None;

        let bundle_policy = *self.bundle_policy.read();
        let (permission_store, container_root) = match self.permission_config.read().clone() {
            Some((store, root)) => (Some(store), Some(root)),
            None => (None, None),
        };

        let path = if let Some(bundle_file) = locate_bundle_file(&raw_path) {
            let bundle_dir = bundle_file
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let bundle = HostBundleManifest::from_file(&bundle_file)?;
            let selected = bundle.select_artifact(bundle_dir, bundle_policy)?;
            if let (Some(store), Some(container_root)) = (&permission_store, &container_root) {
                compiled_checker = Some(prepare_container_and_checker(
                    store,
                    container_root,
                    &bundle.plugin_id,
                    &bundle.permissions,
                )?);
            }
            bundle_plugin_id = Some(bundle.plugin_id);
            selected_runtime_deps = selected.artifact.runtime_deps.clone();
            selected_target_abi = Some((selected.artifact.target, selected.artifact.abi));
            verified_bytes = Some(selected.bytes);
            selected.resolved_path
        } else {
            selected_target_abi = self.artifact_target_abis.read().get(&key).cloned();
            raw_path
        };

        // 3. Classify (from verified in-memory bytes when available) and route to the matching executor.
        let kind = match verified_bytes.as_deref() {
            Some(bytes) => detect_artifact_kind_from_bytes(&path, bytes)?,
            None => {
                let (kind, captured_bytes) = detect_artifact_kind_inner(&path, true)?;
                if let Some(bytes) = captured_bytes {
                    verified_bytes = Some(bytes);
                }
                kind
            }
        };
        if let Some((ref target, ref abi)) = selected_target_abi {
            validate_bundle_target_matches_kind(target, abi, kind, &path)?;
        }
        let config_bytes = serde_json::to_vec(request.config()).unwrap_or_else(|_| b"{}".to_vec());

        let registered_plugin_id = self.artifact_plugin_ids.read().get(&key).cloned();
        let effective_id = bundle_plugin_id
            .as_deref()
            .or(registered_plugin_id.as_deref())
            .unwrap_or(&key);

        // 4. Enforce native dynamic library permission gate for BOTH bundle and raw paths.
        if matches!(kind, ArtifactKind::StabbyCdylib | ArtifactKind::CAbiCdylib) {
            ensure_native_load_allowed_for(
                permission_store.as_ref(),
                compiled_checker.as_deref(),
                effective_id,
                &path,
            )?;
        }

        match kind {
            ArtifactKind::StaticFactory => Ok(None),
            ArtifactKind::StabbyCdylib => {
                let staged = verified_bytes
                    .as_deref()
                    .map(|bytes| stage_verified_native_bytes(bytes, &path))
                    .transpose()?;
                let load_path = staged
                    .as_ref()
                    .map_or(path.as_path(), StagedNativeArtifact::path);
                let runtime_store = self.runtime_store.read().clone();
                let prepared = prepare_stabby_executor(
                    StabbyLoadSource::Path(load_path),
                    &path,
                    self.stabby_unload_policy,
                    &self.native_abi_table,
                    runtime_store.as_ref(),
                    selected_runtime_deps.as_ref(),
                    request.config().clone(),
                    request.inject(),
                )?;
                // `StabbyExecutor::load_*` stages its own private copy via
                // `cordis-executor::library_staging` and closes the input before `dlopen`.
                drop(staged);
                Ok(Some(prepared))
            }
            ArtifactKind::CAbiCdylib => {
                let staged = verified_bytes
                    .as_deref()
                    .map(|bytes| stage_verified_native_bytes(bytes, &path))
                    .transpose()?;
                let load_path = staged
                    .as_ref()
                    .map_or(path.as_path(), StagedNativeArtifact::path);
                let mut def = CAbiDefinition::from_path(&key, load_path)
                    .with_config_bytes(config_bytes)
                    .with_unload_policy(self.c_abi_unload_policy);
                if !request.inject().is_empty() {
                    def = def.with_inject(Self::build_inject_spec(request.inject()));
                }
                let plugin = self
                    .c_abi_executor
                    .plugin(def.name.clone(), def.inject.clone());
                let input = plugin.prepare(def).map_err(|err| ArtifactRoutingError::CAbiLoad {
                    path: path.clone(),
                    message: err.to_string(),
                })?;
                // `CAbiExecutor` stages its own private copy during `prepare()` and closes
                // the input before `dlopen`.
                drop(staged);
                Ok(Some(PreparedPlugin::from_input(plugin, input)))
            }
            ArtifactKind::WasmComponent | ArtifactKind::CoreWasmModule => {
                let compiled_checker = ensure_default_checker(
                    compiled_checker,
                    permission_store.as_ref(),
                    container_root.as_deref(),
                    effective_id,
                )?;
                let mut def = match verified_bytes {
                    Some(bytes) => WasmComponentDefinition::from_bytes(&key, &key, bytes),
                    None => WasmComponentDefinition::from_file(&key, &key, &path),
                }
                .map_err(|err| ArtifactRoutingError::WasmLoad {
                    path: path.clone(),
                    message: err.to_string(),
                })?
                .with_config(CodecId::Json, config_bytes);
                if let Some(checker) = compiled_checker {
                    def = def.with_permission_checker(checker);
                }
                if !request.inject().is_empty() {
                    def = def.with_inject(vec![Self::build_inject_spec(request.inject())]);
                }
                let prepared = self.wasm_executor.prepare_plugin(def).map_err(|err| {
                    ArtifactRoutingError::WasmLoad {
                        path: path.clone(),
                        message: err.to_string(),
                    }
                })?;
                Ok(Some(prepared))
            }
            ArtifactKind::JsPackage => {
                let bundle_hint = selected_target_abi
                    .as_ref()
                    .map(|(t, a)| (t.as_str(), a.as_str()));
                let tier = detect_js_execution_tier(&path, request.config(), bundle_hint);
                match tier {
                    JsExecutionTier::QuickJsDefault => {
                        if let Some(handler) = self.js_handler.read().clone() {
                            let prepared =
                                handler(&path, request).map_err(|err| ArtifactRoutingError::JsLoad {
                                    path: path.clone(),
                                    message: err.to_string(),
                                })?;
                            return Ok(Some(prepared));
                        }
                        let compiled_checker = ensure_default_checker(
                            compiled_checker,
                            permission_store.as_ref(),
                            container_root.as_deref(),
                            effective_id,
                        )?;
                        let mut def = QuickJsDefinition::from_path(effective_id, &path)
                            .map_err(|err| ArtifactRoutingError::JsLoad {
                                path: path.clone(),
                                message: err.to_string(),
                            })?
                            .with_config(request.config().clone());
                        if let Some(checker) = compiled_checker {
                            def = def.with_permission_checker(checker);
                        }
                        if !request.inject().is_empty() {
                            def = def.with_inject(Self::build_inject_spec(request.inject()));
                        }
                        let prepared = self.quickjs_executor.prepare_plugin(def).map_err(|err| {
                            ArtifactRoutingError::JsLoad {
                                path: path.clone(),
                                message: err.to_string(),
                            }
                        })?;
                        Ok(Some(prepared))
                    }
                    JsExecutionTier::V8Compatibility => {
                        let v8_handler = self.v8_js_handler.read().clone();
                        let js_handler = if v8_handler.is_none() {
                            self.js_handler.read().clone()
                        } else {
                            None
                        };
                        if v8_handler.is_none() && js_handler.is_none() {
                            return Err(ArtifactRoutingError::JsHandlerMissing {
                                path: path.clone(),
                            });
                        }
                        let already_registered = self
                            .v8_domain_manager
                            .current_domain()
                            .is_some_and(|d| {
                                d.mounted_plugins().iter().any(|id| id == effective_id)
                            });
                        let domain = self.v8_domain_manager.get_or_mount_domain(effective_id);
                        let result = if let Some(v8_handler) = v8_handler {
                            v8_handler(Arc::clone(&domain), &path, request)
                        } else if let Some(handler) = js_handler {
                            handler(&path, request)
                        } else {
                            unreachable!("handler presence verified above")
                        };
                        match result {
                            Ok(prepared) => Ok(Some(prepared)),
                            Err(err) => {
                                if !already_registered {
                                    domain.unregister_plugin(effective_id);
                                }
                                Err(ArtifactRoutingError::JsLoad {
                                    path: path.clone(),
                                    message: err.to_string(),
                                })
                            }
                        }
                    }
                }
            }
        }
    }
}

fn ensure_default_checker(
    compiled_checker: Option<Arc<PermissionChecker>>,
    permission_store: Option<&Arc<parking_lot::RwLock<HostPermissionStore>>>,
    container_root: Option<&Path>,
    effective_id: &str,
) -> Result<Option<Arc<PermissionChecker>>, ArtifactRoutingError> {
    if compiled_checker.is_some() {
        return Ok(compiled_checker);
    }
    if let (Some(store), Some(container_root)) = (permission_store, container_root) {
        let default_entitlements = cordis_plugin_abi::v1::PermissionEntitlements::default();
        return Ok(Some(prepare_container_and_checker(
            store,
            container_root,
            effective_id,
            &default_entitlements,
        )?));
    }
    Ok(None)
}

pub(crate) enum StabbyLoadSource<'a> {
    Path(&'a Path),
    StagedLease(Arc<StagedFileLease>),
}

/// Shared `StabbyExecutor` preparation used by both `UnifiedArtifactResolver`
/// and `HotReloadController`, preserving `runtime_deps` preloading and
/// `InjectSpec` merging across both paths.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_stabby_executor(
    source: StabbyLoadSource<'_>,
    display_path: &Path,
    unload_policy: StabbyUnloadPolicy,
    native_abi_table: &Arc<NativeAbiTable>,
    runtime_store: Option<&Arc<RuntimeStore>>,
    runtime_deps: Option<&RuntimeDeps>,
    config: serde_json::Value,
    inject: &[InjectEntry],
) -> Result<PreparedPlugin, ArtifactRoutingError> {
    let preloaded = match (runtime_deps, runtime_store) {
        (Some(deps), Some(store)) => Some(store.preload(deps).map_err(|err| {
            ArtifactRoutingError::StabbyLoad {
                path: display_path.to_path_buf(),
                message: format!("failed to preload runtime_deps: {err}"),
            }
        })?),
        _ => None,
    };
    let loaded_exec = match (source, preloaded) {
        (StabbyLoadSource::Path(load_path), Some(preloaded)) => {
            StabbyExecutor::load_with_runtime(load_path, unload_policy, preloaded)
        }
        (StabbyLoadSource::Path(load_path), None) => {
            StabbyExecutor::load_with_policy(load_path, unload_policy)
        }
        (StabbyLoadSource::StagedLease(lease), Some(preloaded)) => {
            StabbyExecutor::load_with_staged_lease_and_runtime(lease, unload_policy, preloaded)
        }
        (StabbyLoadSource::StagedLease(lease), None) => {
            StabbyExecutor::load_with_staged_lease(lease, unload_policy)
        }
    };
    let exec = Arc::new(
        loaded_exec
            .map_err(|err| ArtifactRoutingError::StabbyLoad {
                path: display_path.to_path_buf(),
                message: err.to_string(),
            })?
            .with_native_abi_table(Arc::clone(native_abi_table)),
    );
    let mut plugin = exec.as_plugin();
    if !inject.is_empty() {
        let mut spec = InjectSpec::none();
        for name in exec.inject() {
            spec = spec.require(name);
        }
        for entry in inject {
            match entry {
                InjectEntry::Required(name) | InjectEntry::Configured { service: name, .. } => {
                    spec = spec.require(name.clone());
                }
            }
        }
        plugin = plugin.with_inject(spec);
    }
    drop(exec);
    let input = plugin
        .prepare(config)
        .map_err(|err| ArtifactRoutingError::StabbyLoad {
            path: display_path.to_path_buf(),
            message: err.to_string(),
        })?;
    Ok(PreparedPlugin::from_input(plugin, input))
}

/// Creates and returns per-plugin container directories (`data`, `cache`, `tmp`)
/// under `container_root/<plugin_id>`.
pub(crate) fn prepare_container_dirs(
    container_root: &Path,
    plugin_id: &str,
) -> Result<ContainerDirs, (PathBuf, std::io::Error)> {
    let base = container_root.join(plugin_id);
    let dirs = ContainerDirs {
        data_dir: base.join("data"),
        cache_dir: base.join("cache"),
        tmp_dir: base.join("tmp"),
    };
    for dir in [&dirs.data_dir, &dirs.cache_dir, &dirs.tmp_dir] {
        std::fs::create_dir_all(dir).map_err(|source| (dir.clone(), source))?;
    }
    Ok(dirs)
}

/// Validates `plugin_id`, creates its container directories, and compiles a
/// [`PermissionChecker`] from `store` and `entitlements`.
pub(crate) fn prepare_container_and_checker(
    store: &RwLock<HostPermissionStore>,
    container_root: &Path,
    plugin_id: &str,
    entitlements: &cordis_plugin_abi::v1::PermissionEntitlements,
) -> Result<Arc<PermissionChecker>, ArtifactRoutingError> {
    cordis_plugin_abi::v1::validate_plugin_id(plugin_id).map_err(|reason| {
        ArtifactRoutingError::Permission(PermissionHostError::Compile(
            cordis_permissions::PermissionError::InvalidManifest {
                plugin_id: plugin_id.to_owned(),
                reason: reason.to_owned(),
            },
        ))
    })?;
    let dirs = prepare_container_dirs(container_root, plugin_id)
        .map_err(|(path, source)| ArtifactRoutingError::Io { path, source })?;
    let checker = store.read().compile_checker(plugin_id, entitlements, dirs)?;
    Ok(Arc::new(checker))
}

pub(crate) fn locate_bundle_file(path: &Path) -> Option<PathBuf> {
    if path.is_file() && path.file_name().and_then(|n| n.to_str()) == Some("cordis.bundle.json") {
        return Some(path.to_path_buf());
    }
    if path.is_dir() {
        let candidate = path.join("cordis.bundle.json");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use cordis_core::Context;
    use sha2::{Digest, Sha256};

    use super::*;
    use crate::hot_reload::{HotReloadController, HotReloadPolicy};
    use crate::plan::PluginEntry;

    struct RestoreCwd(PathBuf);

    impl Drop for RestoreCwd {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.0);
        }
    }

    fn sha256_prefixed(bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        let mut hex = String::with_capacity(64);
        for b in h.finalize() {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        format!("sha256:{hex}")
    }

    fn minimal_core_wasm() -> Vec<u8> {
        wat::parse_str(
            r#"
            (module
                (memory (export "memory") 1)
                (func (export "cordis_alloc") (param i32) (result i32) (i32.const 1024))
                (func (export "cordis_free") (param i32 i32))
                (func (export "cordis_plugin_entry") (param i32 i32) (result i32) (i32.const 0))
            )
            "#,
        )
        .expect("valid minimal core wasm")
    }

    fn compile_minimal_c_abi_lib(dir: &Path, stem: &str) -> PathBuf {
        let c_src = r#"
#include <stdint.h>
#include <stddef.h>
#include <stdlib.h>
#ifdef _WIN32
#define CORDIS_EXPORT __declspec(dllexport)
#else
#define CORDIS_EXPORT
#endif
CORDIS_EXPORT uint8_t *cordis_alloc(size_t size) { return (uint8_t *)malloc(size ? size : 1); }
CORDIS_EXPORT void cordis_free(uint8_t *ptr, size_t size) { (void)size; free(ptr); }
CORDIS_EXPORT int32_t cordis_plugin_entry(void *raw_ctx, const uint8_t *cfg_ptr, size_t cfg_len) {
    (void)raw_ctx; (void)cfg_ptr; (void)cfg_len;
    return 0;
}
"#;
        let src_path = dir.join(format!("{stem}.c"));
        let lib_path = dir.join(format!(
            "{}{stem}{}",
            std::env::consts::DLL_PREFIX,
            std::env::consts::DLL_SUFFIX
        ));
        std::fs::write(&src_path, c_src).expect("write C source");
        let cc_env = std::env::var_os("CC");
        let use_msvc = match cc_env.as_deref() {
            Some(cc) => Path::new(cc)
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.eq_ignore_ascii_case("cl")
                        || name.eq_ignore_ascii_case("cl.exe")
                        || name.eq_ignore_ascii_case("clang-cl")
                        || name.eq_ignore_ascii_case("clang-cl.exe")
                }),
            None => cfg!(target_env = "msvc"),
        };
        let cc = cc_env.unwrap_or_else(|| if use_msvc { "cl.exe" } else { "cc" }.into());
        let mut cmd = Command::new(&cc);
        if use_msvc {
            let obj_path = src_path.with_extension("obj");
            if let Some(parent) = lib_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                cmd.current_dir(parent);
            }
            cmd.args(["/nologo", "/LD", "/O2"])
                .arg(format!("/Fo:{}", obj_path.display()))
                .arg(format!("/Fe:{}", lib_path.display()))
                .arg(&src_path);
        } else {
            cmd.arg("-shared");
            if !cfg!(windows) {
                cmd.arg("-fPIC");
            }
            cmd.args(["-O2", "-o"]).arg(&lib_path).arg(&src_path);
        }
        let out = cmd.output().expect("invoke C compiler");
        assert!(
            out.status.success(),
            "C compiler failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        lib_path
    }

    fn list_verified_native_temp_dirs() -> HashSet<PathBuf> {
        std::fs::read_dir(std::env::temp_dir())
            .expect("read temp_dir")
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("cordis-verified-native-"))
            })
            .collect()
    }

    #[tokio::test]
    async fn relative_cordis_bundle_json_parent_resolves_to_current_dir() {
        let dir = tempfile::TempDir::new().expect("create tempdir");
        let wasm_bytes = minimal_core_wasm();
        let wasm_rel = "plugin.wasm";
        std::fs::write(dir.path().join(wasm_rel), &wasm_bytes).expect("write wasm");

        let manifest = serde_json::json!({
            "bundle_schema": 1,
            "plugin_id": "rel.bundle.demo",
            "version": "1.0.0",
            "host_compat": ">= 0.6.0 < 1.0.0",
            "permissions": {
                "schema_version": 1,
                "defines": [],
                "required": [],
                "optional": []
            },
            "artifacts": [
                {
                    "target": "wasm",
                    "abi": "core-wasm-v1",
                    "triple": "wasm32-unknown-unknown",
                    "entry": wasm_rel,
                    "artifact_digest": sha256_prefixed(&wasm_bytes)
                }
            ]
        });
        std::fs::write(
            dir.path().join("cordis.bundle.json"),
            serde_json::to_vec_pretty(&manifest).expect("serialize manifest"),
        )
        .expect("write cordis.bundle.json");

        let staging_dir = tempfile::TempDir::new().expect("create staging tempdir");
        let orig_cwd = std::env::current_dir().expect("get cwd");
        let _restore = RestoreCwd(orig_cwd);
        std::env::set_current_dir(dir.path()).expect("set cwd to bundle dir");

        let rel_bundle = Path::new("cordis.bundle.json");
        assert_eq!(rel_bundle.parent(), Some(Path::new("")));

        // 1. UnifiedArtifactResolver::resolve must resolve relative "cordis.bundle.json"
        let resolver = UnifiedArtifactResolver::new().expect("create resolver");
        resolver.register_artifact_path("rel.bundle.demo", rel_bundle);
        let mut entry = PluginEntry::new(serde_json::json!({}));
        entry.key = Some("rel.bundle.demo".to_owned());
        let prepared = resolver
            .resolve(PluginRequest::from_entry(&entry))
            .expect("resolve relative cordis.bundle.json")
            .expect("prepared plugin");
        drop(prepared);

        // 2. HotReloadController::mount must also resolve relative "cordis.bundle.json"
        let controller = HotReloadController::new(
            Context::new(),
            staging_dir.path(),
            HotReloadPolicy::default(),
        )
        .expect("create controller");
        let receipt = controller
            .mount("rel.bundle.demo", rel_bundle, serde_json::json!({}), vec![])
            .await
            .expect("mount relative cordis.bundle.json");
        assert_eq!(receipt.artifact_kind, ArtifactKind::CoreWasmModule);
        controller.shutdown_all().await.expect("shutdown_all");
    }

    #[test]
    fn raw_native_captures_bytes_and_cleans_up_short_lived_staging_dir() {
        let dir = tempfile::TempDir::new().expect("create tempdir");
        let lib_path = compile_minimal_c_abi_lib(dir.path(), "short_lived_stage");
        let expected_bytes = std::fs::read(&lib_path).expect("read compiled lib");

        // Verify detect_artifact_kind_inner captures raw native bytes when capture_bytes = true.
        let (kind, captured) =
            detect_artifact_kind_inner(&lib_path, true).expect("detect raw native lib");
        assert_eq!(kind, ArtifactKind::CAbiCdylib);
        assert_eq!(captured.as_deref(), Some(expected_bytes.as_slice()));

        // Verify UnifiedArtifactResolver::resolve cleans up its short-lived `cordis-verified-native-*`
        // TempDir immediately even under RetainMapping (both for raw and bundled native libraries).
        let before = list_verified_native_temp_dirs();
        let resolver = UnifiedArtifactResolver::new()
            .expect("create resolver")
            .with_c_abi_unload_policy(CAbiUnloadPolicy::RetainMapping);
        resolver.register_artifact_path("native.raw", &lib_path);

        let mut entry = PluginEntry::new(serde_json::json!({}));
        entry.key = Some("native.raw".to_owned());
        let prepared = resolver
            .resolve(PluginRequest::from_entry(&entry))
            .expect("resolve raw native lib")
            .expect("prepared native plugin");
        let after_raw = list_verified_native_temp_dirs();
        let leaked_raw: Vec<_> = after_raw.difference(&before).collect();
        assert!(
            leaked_raw.is_empty(),
            "short-lived cordis-verified-native-* dir leaked after raw resolve: {leaked_raw:?}"
        );
        drop(prepared);

        // Also test a bundled native library.
        let bundle_dir = tempfile::TempDir::new().expect("create bundle tempdir");
        let bundled_lib = bundle_dir
            .path()
            .join(lib_path.file_name().expect("lib filename"));
        std::fs::copy(&lib_path, &bundled_lib).expect("copy lib into bundle");
        let manifest = serde_json::json!({
            "bundle_schema": 1,
            "plugin_id": "native.bundled.demo",
            "version": "1.0.0",
            "host_compat": ">= 0.6.0 < 1.0.0",
            "permissions": {
                "schema_version": 1,
                "defines": [],
                "required": [],
                "optional": []
            },
            "artifacts": [
                {
                    "target": "native",
                    "abi": "c-abi-v1",
                    "triple": crate::bundle_routing::current_host_triple(),
                    "entry": bundled_lib.file_name().unwrap().to_str().unwrap(),
                    "artifact_digest": sha256_prefixed(&expected_bytes)
                }
            ]
        });
        let manifest_path = bundle_dir.path().join("cordis.bundle.json");
        std::fs::write(
            &manifest_path,
            serde_json::to_vec_pretty(&manifest).expect("serialize bundle manifest"),
        )
        .expect("write manifest");

        resolver.register_artifact_path("native.bundled", &manifest_path);
        let mut bundle_entry = PluginEntry::new(serde_json::json!({}));
        bundle_entry.key = Some("native.bundled".to_owned());
        let prepared_bundle = resolver
            .resolve(PluginRequest::from_entry(&bundle_entry))
            .expect("resolve bundled native lib")
            .expect("prepared bundled native plugin");
        let after_bundle = list_verified_native_temp_dirs();
        let leaked_bundle: Vec<_> = after_bundle.difference(&before).collect();
        assert!(
            leaked_bundle.is_empty(),
            "short-lived cordis-verified-native-* dir leaked after bundle resolve: {leaked_bundle:?}"
        );
        drop(prepared_bundle);
    }

    #[tokio::test]
    async fn js_tier_routing_defaults_to_quickjs_with_zero_v8_and_lazily_mounts_singleton_v8() {
        use std::convert::Infallible;
        use parking_lot::Mutex;

        struct NoopV8Plugin;
        impl Plugin for NoopV8Plugin {
            type Config = ();
            type Input = ();
            type PrepareError = Infallible;
            type ApplyError = Infallible;

            fn prepare(&self, _: ()) -> Result<(), Infallible> {
                Ok(())
            }

            async fn apply(&self, _: Context, _: &()) -> Result<(), Infallible> {
                Ok(())
            }
        }

        let dir = tempfile::TempDir::new().expect("create tempdir");
        let default_js = dir.path().join("default_plugin.mjs");
        std::fs::write(
            &default_js,
            r#"
            export function setup(ctx, cfg) {
                ctx.provide("double", (req) => req.n * 2);
            }
            "#,
        )
        .expect("write default_plugin.mjs");

        let v8_a = dir.path().join("node_a.mjs");
        std::fs::write(&v8_a, "// @cordis-runtime node
export function setup() {}
")
            .expect("write node_a.mjs");

        let v8_b = dir.path().join("web_t059_b.mjs");
        std::fs::write(&v8_b, "// @cordis-runtime web-t059
export function setup() {}
")
            .expect("write web_t059_b.mjs");

        let resolver = UnifiedArtifactResolver::new().expect("create resolver");
        let observed_domains: Arc<Mutex<Vec<Arc<V8CompatibilityDomain>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let observed_clone = Arc::clone(&observed_domains);
        resolver.register_v8_handler(move |domain, _path, _req| {
            observed_clone.lock().push(domain);
            let plugin = NoopV8Plugin;
            let input = plugin.prepare(())?;
            Ok::<_, Infallible>(PreparedPlugin::from_input(plugin, input))
        });

        resolver.register_artifact_path("js.default", &default_js);
        resolver.register_artifact_path("js.node_a", &v8_a);
        resolver.register_artifact_path("js.web_t059_b", &v8_b);

        // 1. Default JS plugin routes to QuickJsExecutor with ZERO V8 domains mounted.
        assert_eq!(resolver.v8_domain_manager().mount_count(), 0);
        let mut entry_default = PluginEntry::new(serde_json::json!({}));
        entry_default.key = Some("js.default".to_owned());
        let prepared_default = resolver
            .resolve(PluginRequest::from_entry(&entry_default))
            .expect("resolve default JS")
            .expect("prepared default JS");
        assert_eq!(resolver.v8_domain_manager().mount_count(), 0);
        assert!(!resolver.v8_domain_manager().is_mounted());

        let root = Context::new();
        let scope = root
            .spawn(prepared_default)
            .await
            .expect("spawn default QuickJS plugin");
        assert_eq!(resolver.quickjs_executor().live_instance_count(), 1);
        let rt = resolver
            .quickjs_executor()
            .get_mounted_runtime("js.default")
            .expect("mounted QuickJS runtime");
        let doubled = rt
            .invoke_service("double", serde_json::json!({ "n": 21 }))
            .expect("invoke QuickJS service");
        assert_eq!(doubled, serde_json::json!(42));
        drop(rt);
        scope.dispose().await.expect("dispose QuickJS scope");
        assert_eq!(resolver.quickjs_executor().live_instance_count(), 0);

        // 2. First explicit Node/V8-compat plugin lazily mounts exactly 1 shared V8CompatibilityDomain.
        let mut entry_a = PluginEntry::new(serde_json::json!({}));
        entry_a.key = Some("js.node_a".to_owned());
        let _prep_a = resolver
            .resolve(PluginRequest::from_entry(&entry_a))
            .expect("resolve node_a")
            .expect("prepared node_a");
        assert!(resolver.v8_domain_manager().is_mounted());
        assert_eq!(resolver.v8_domain_manager().mount_count(), 1);

        // 3. Second WebT059/V8-compat plugin reuses the exact same singleton domain.
        let mut entry_b = PluginEntry::new(serde_json::json!({}));
        entry_b.key = Some("js.web_t059_b".to_owned());
        let _prep_b = resolver
            .resolve(PluginRequest::from_entry(&entry_b))
            .expect("resolve web_t059_b")
            .expect("prepared web_t059_b");
        assert_eq!(resolver.v8_domain_manager().mount_count(), 1);

        let domains = observed_domains.lock();
        assert_eq!(domains.len(), 2);
        assert!(Arc::ptr_eq(&domains[0], &domains[1]));
        assert_eq!(
            domains[0].mounted_plugins(),
            vec!["js.node_a".to_owned(), "js.web_t059_b".to_owned()]
        );
    }

    #[test]
    fn v8_missing_or_failing_handler_avoids_premature_mount_and_leaked_registration() {
        let dir = tempfile::TempDir::new().expect("create tempdir");
        let v8_js = dir.path().join("node_fail.mjs");
        std::fs::write(&v8_js, "// @cordis-runtime node
export function setup() {}
")
            .expect("write node_fail.mjs");

        // (a) Missing handler returns JsHandlerMissing without mounting the V8 domain.
        let resolver = UnifiedArtifactResolver::new().expect("create resolver");
        resolver.register_artifact_path("js.v8_missing", &v8_js);
        let mut entry = PluginEntry::new(serde_json::json!({}));
        entry.key = Some("js.v8_missing".to_owned());
        let err = resolver
            .resolve(PluginRequest::from_entry(&entry))
            .err()
            .expect("missing V8 handler must error");
        assert!(
            matches!(err, ArtifactRoutingError::JsHandlerMissing { .. }),
            "expected JsHandlerMissing, got {err:?}"
        );
        assert_eq!(resolver.v8_domain_manager().mount_count(), 0);
        assert!(!resolver.v8_domain_manager().is_mounted());

        // (b) Failing V8 handler unregisters effective_id from domain.mounted_plugins.
        let observed: Arc<parking_lot::Mutex<Option<Arc<V8CompatibilityDomain>>>> = Arc::new(parking_lot::Mutex::new(None));
        let observed_clone = Arc::clone(&observed);
        resolver.register_v8_handler(move |domain, _path, _req| {
            *observed_clone.lock() = Some(domain);
            Err::<PreparedPlugin, _>(std::io::Error::other("simulated v8 load failure"))
        });
        resolver.register_artifact_path("js.v8_fail", &v8_js);
        let mut fail_entry = PluginEntry::new(serde_json::json!({}));
        fail_entry.key = Some("js.v8_fail".to_owned());
        let err = resolver
            .resolve(PluginRequest::from_entry(&fail_entry))
            .err()
            .expect("failing V8 handler must error");
        assert!(
            matches!(err, ArtifactRoutingError::JsLoad { .. }),
            "expected JsLoad, got {err:?}"
        );
        let domain = observed
            .lock()
            .clone()
            .expect("v8 handler should have received domain");
        assert!(
            domain.mounted_plugins().is_empty(),
            "failed V8 load must unregister plugin, found {:?}",
            domain.mounted_plugins()
        );
    }

    #[test]
    fn v8_failed_reload_preserves_already_registered_plugin() {
        use std::convert::Infallible;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use cordis_core::{Context, Plugin};

        struct NoopV8Plugin;
        impl Plugin for NoopV8Plugin {
            type Config = ();
            type Input = ();
            type PrepareError = Infallible;
            type ApplyError = Infallible;

            fn prepare(&self, _: ()) -> Result<(), Infallible> {
                Ok(())
            }

            async fn apply(&self, _: Context, _: &()) -> Result<(), Infallible> {
                Ok(())
            }
        }

        let dir = tempfile::TempDir::new().expect("create tempdir");
        let v8_js = dir.path().join("node_reload.mjs");
        std::fs::write(&v8_js, "// @cordis-runtime node
export function setup() {}
")
            .expect("write node_reload.mjs");

        let resolver = UnifiedArtifactResolver::new().expect("create resolver");
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);
        resolver.register_v8_handler(move |_domain, _path, _req| {
            let attempt = calls_clone.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 {
                let plugin = NoopV8Plugin;
                let input = plugin.prepare(()).expect("prepare noop");
                Ok(PreparedPlugin::from_input(plugin, input))
            } else {
                Err(std::io::Error::other("simulated reload failure"))
            }
        });

        resolver.register_artifact_path("js.v8_reload", &v8_js);
        let mut entry = PluginEntry::new(serde_json::json!({}));
        entry.key = Some("js.v8_reload".to_owned());

        // First resolve succeeds and registers `js.v8_reload` in the V8 domain.
        let _initial = resolver
            .resolve(PluginRequest::from_entry(&entry))
            .expect("initial V8 resolve should succeed")
            .expect("initial V8 plugin");
        let domain = resolver
            .v8_domain_manager()
            .current_domain()
            .expect("V8 domain must be mounted");
        assert_eq!(domain.mounted_plugins(), vec!["js.v8_reload".to_owned()]);

        // Second resolve (hot-reload candidate) fails; active registration must remain intact.
        let err = resolver
            .resolve(PluginRequest::from_entry(&entry))
            .err()
            .expect("second V8 resolve must fail");
        assert!(
            matches!(err, ArtifactRoutingError::JsLoad { .. }),
            "expected JsLoad, got {err:?}"
        );
        assert_eq!(
            domain.mounted_plugins(),
            vec!["js.v8_reload".to_owned()],
            "failed reload must preserve already-registered plugin in V8 domain"
        );
    }

    #[test]
    fn staged_js_with_registered_v8_target_abi_routes_to_v8_tier() {
        use std::convert::Infallible;
        use cordis_core::{Context, Plugin};

        struct NoopV8Plugin;
        impl Plugin for NoopV8Plugin {
            type Config = ();
            type Input = ();
            type PrepareError = Infallible;
            type ApplyError = Infallible;

            fn prepare(&self, _: ()) -> Result<(), Infallible> {
                Ok(())
            }

            async fn apply(&self, _: Context, _: &()) -> Result<(), Infallible> {
                Ok(())
            }
        }

        let dir = tempfile::TempDir::new().expect("create tempdir");
        // Plain JS file without any `@cordis-runtime node` comment; tier must come from target/ABI hint.
        let staged_js = dir.path().join("staged_v8_bundle.mjs");
        std::fs::write(&staged_js, "export function setup() {}
")
            .expect("write staged_v8_bundle.mjs");

        let resolver = UnifiedArtifactResolver::new().expect("create resolver");
        let v8_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let v8_called_clone = Arc::clone(&v8_called);
        resolver.register_v8_handler(move |_domain, _path, _req| {
            v8_called_clone.store(true, std::sync::atomic::Ordering::SeqCst);
            let plugin = NoopV8Plugin;
            let input = plugin.prepare(())?;
            Ok::<_, Infallible>(PreparedPlugin::from_input(plugin, input))
        });

        resolver.register_artifact_path("js.staged_v8", &staged_js);
        resolver.register_target_abi("js.staged_v8", ("js-v8".to_owned(), "v8".to_owned()));

        let mut entry = PluginEntry::new(serde_json::json!({}));
        entry.key = Some("js.staged_v8".to_owned());
        let _prepared = resolver
            .resolve(PluginRequest::from_entry(&entry))
            .expect("resolve staged V8 JS")
            .expect("prepared staged V8 JS");

        assert!(
            v8_called.load(std::sync::atomic::Ordering::SeqCst),
            "registered (js-v8, v8) target/ABI hint must route to V8Compatibility tier"
        );
        let domain = resolver
            .v8_domain_manager()
            .current_domain()
            .expect("V8 domain should be mounted");
        assert_eq!(domain.mounted_plugins(), vec!["js.staged_v8".to_owned()]);
    }
}
