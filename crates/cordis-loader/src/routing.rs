//! Unified polyglot artifact detection and executor routing for [`crate::LoadPlan`].
//!
//! [`UnifiedArtifactResolver`] implements [`crate::PluginResolver`] to route
//! declarative Loader entries automatically across:
//! - static Rust plugin factories (`StaticFactory`),
//! - native `stabby` `cdylib` shared libraries (`StabbyCdylib`),
//! - minimal `extern "C"` native shared libraries (`CAbiCdylib`),
//! - Wasm Components targeting `cordis:plugin@0.2.0` (`WasmComponent`),
//! - C-symbol Core Wasm modules targeting `c_abi_v1` (`CoreWasmModule`), and
//! - JS/TS packages via the lazy-loaded `embedded_bun` domain or custom handler (`JsPackage`).

use std::collections::HashMap;
use std::error::Error;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cordis_bundle::{SafeRelPath, WasmBundleExtension, safe_fs};
use cordis_core::{InjectSpec, Plugin, PreparedPlugin};
use cordis_executor::{
    CAbiDefinition, CAbiExecutor, CAbiUnloadPolicy, CodecId, ExecutorMetrics, NativeAbiTable,
    RuntimeDeps, RuntimeStore, StabbyExecutor, StabbyUnloadPolicy, StagedFileLease,
    WasmArtifactKind, WasmComponentDefinition, WasmtimeExecutor, detect_wasm_artifact_kind,
};
use cordis_permissions::{
    PermissionChecker, PermissionGrant, PermissionPolicyInterner, PermissionPreset,
    PluginAuthority, SharedPermissionRules,
};
use cordis_permissions_contract::validate_plugin_id;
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
    /// Encountered a JS/TS package when no `embedded_bun` domain or JS handler is available.
    #[error("JS/TS runtime unavailable for `{path}`: {reason}")]
    JsRuntimeUnavailable {
        /// JS/TS artifact path.
        path: PathBuf,
        /// Reason the JS/TS runtime could not be started or is unconfigured.
        reason: String,
    },
    /// The registered JS/TS artifact handler returned an error.
    #[error("JS plugin load failed for `{path}`: {message}")]
    JsLoad {
        /// JS artifact path.
        path: PathBuf,
        /// Diagnostic message.
        message: String,
    },
    /// Failed to serialize plugin configuration JSON into wire bytes.
    #[error("failed to serialize config for plugin `{key}`: {source}")]
    ConfigSerialize {
        /// Resolve key.
        key: String,
        /// Underlying JSON serialization error.
        #[source]
        source: serde_json::Error,
    },
    /// Invalid service dependency entry in `inject`.
    #[error("invalid inject specification: {reason}")]
    InvalidInject {
        /// Diagnostic reason.
        reason: String,
    },
    /// Artifact declared `runtime_deps` but no host `RuntimeStore` was configured.
    #[error("artifact `{path}` declares runtime_deps but no host RuntimeStore is configured")]
    RuntimeStoreMissing {
        /// Artifact path.
        path: PathBuf,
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
/// Host-owned shared runtime environment injected into [`UnifiedArtifactResolver`].
///
/// Owns the canonical [`PermissionPolicyInterner`], [`ExecutorMetrics`], optional
/// [`RuntimeStore`], optional [`HostPermissionStore`] + container root, and lazy
/// `embedded_bun` runtime domain state (starting 0 JS domains until a JS/TS plugin is loaded).
pub struct HostRuntimeEnv {
    permission_interner: Arc<PermissionPolicyInterner>,
    metrics: Arc<ExecutorMetrics>,
    default_preset: PermissionPreset,
    runtime_store: RwLock<Option<Arc<RuntimeStore>>>,
    permission_config: RwLock<Option<PermissionStoreConfig>>,
    #[cfg(all(feature = "embedded-bun", target_os = "linux"))]
    embedded_bun_domain: RwLock<Option<EmbeddedBunDomainConfig>>,
    js_domains_started: AtomicUsize,
}

type PermissionStoreConfig = (Arc<RwLock<HostPermissionStore>>, PathBuf);

#[cfg(all(feature = "embedded-bun", target_os = "linux"))]
type EmbeddedBunDomainConfig = (
    Arc<cordis_executor::LazyRuntimeDomain<cordis_executor::embedded_bun::Domain>>,
    Arc<cordis_executor::embedded_bun::WorkerProjections>,
    &'static std::ffi::CStr,
    &'static std::ffi::CStr,
);

impl HostRuntimeEnv {
    /// Creates a fail-closed default [`HostRuntimeEnv`] with `PermissionPreset::Restricted`,
    /// no preopen container dirs, no `RuntimeStore`, and 0 `embedded_bun` domains started.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            permission_interner: PermissionPolicyInterner::new(),
            metrics: Arc::new(ExecutorMetrics::new()),
            default_preset: PermissionPreset::Restricted,
            runtime_store: RwLock::new(None),
            permission_config: RwLock::new(None),
            #[cfg(all(feature = "embedded-bun", target_os = "linux"))]
            embedded_bun_domain: RwLock::new(None),
            js_domains_started: AtomicUsize::new(0),
        })
    }

    /// Returns the host-owned [`PermissionPolicyInterner`].
    #[must_use]
    pub fn permission_interner(&self) -> &Arc<PermissionPolicyInterner> {
        &self.permission_interner
    }

    /// Returns the host-owned [`ExecutorMetrics`].
    #[must_use]
    pub fn metrics(&self) -> &Arc<ExecutorMetrics> {
        &self.metrics
    }

    /// Returns the default fail-closed [`PermissionPreset`] (`PermissionPreset::Restricted`).
    #[must_use]
    pub const fn default_preset(&self) -> PermissionPreset {
        self.default_preset
    }

    /// Configures or replaces the host [`RuntimeStore`].
    pub fn set_runtime_store(&self, store: Arc<RuntimeStore>) {
        *self.runtime_store.write() = Some(store);
    }

    /// Returns the configured [`RuntimeStore`], if any.
    #[must_use]
    pub fn runtime_store(&self) -> Option<Arc<RuntimeStore>> {
        self.runtime_store.read().clone()
    }

    /// Configures or replaces the host [`HostPermissionStore`] and container root.
    pub fn set_permission_store(
        &self,
        store: Arc<RwLock<HostPermissionStore>>,
        container_root: impl Into<PathBuf>,
    ) {
        *self.permission_config.write() = Some((store, container_root.into()));
    }

    /// Returns the configured [`HostPermissionStore`] and container root, if any.
    #[must_use]
    pub fn permission_config(&self) -> Option<PermissionStoreConfig> {
        self.permission_config.read().clone()
    }

    /// Attaches a lazy `embedded_bun` runtime domain manager and its worker-bound
    /// [`WorkerProjections`](cordis_executor::embedded_bun::WorkerProjections) table
    /// (`0` domains started until first use).
    #[cfg(all(feature = "embedded-bun", target_os = "linux"))]
    pub fn set_embedded_bun_domain(
        &self,
        domain: Arc<cordis_executor::LazyRuntimeDomain<cordis_executor::embedded_bun::Domain>>,
        projections: Arc<cordis_executor::embedded_bun::WorkerProjections>,
        activate: &'static std::ffi::CStr,
        retire: &'static std::ffi::CStr,
    ) {
        *self.embedded_bun_domain.write() = Some((domain, projections, activate, retire));
    }

    /// Returns the configured lazy `embedded_bun` runtime domain manager and its
    /// worker-bound projections table, if any.
    #[cfg(all(feature = "embedded-bun", target_os = "linux"))]
    #[must_use]
    pub fn embedded_bun_domain(&self) -> Option<EmbeddedBunDomainConfig> {
        self.embedded_bun_domain.read().clone()
    }

    /// Returns the number of `embedded_bun` runtime domains currently started (`0` when no
    /// JS/TS plugins have been loaded).
    #[must_use]
    pub fn embedded_bun_domains_started(&self) -> usize {
        #[allow(unused_mut)]
        let mut count = self.js_domains_started.load(Ordering::Acquire);
        #[cfg(all(feature = "embedded-bun", target_os = "linux"))]
        if let Some((domain, _, _, _)) = self.embedded_bun_domain.read().as_ref()
            && domain.is_started()
        {
            count = count.max(1);
        }
        count
    }

    /// Compiles a default fail-closed [`PluginAuthority`] (`PermissionPreset::Restricted`,
    /// empty `ContainerDirs` with no host preopens) interned in this host environment.
    #[must_use]
    pub fn default_restricted_authority(&self, plugin_id: &str) -> Arc<PluginAuthority> {
        let slot = self
            .permission_interner
            .intern(SharedPermissionRules::default());
        Arc::new(PluginAuthority::from_grant(PermissionGrant::from_slot(
            plugin_id,
            ContainerDirs::new("", "", ""),
            slot,
        )))
    }
}

/// Unified [`PluginResolver`] that routes declarative Loader plan entries to
/// static Rust factories, `StabbyExecutor`, `CAbiExecutor`, `WasmtimeExecutor`
/// (both Wasm Components and Core Wasm modules), and the lazy `embedded_bun` JS/TS lane.
pub struct UnifiedArtifactResolver {
    static_factories: RwLock<HashMap<String, Arc<StaticFactoryFn>>>,
    artifact_paths: RwLock<HashMap<String, PathBuf>>,
    artifact_checkers: RwLock<HashMap<String, Arc<PermissionChecker>>>,
    artifact_plugin_ids: RwLock<HashMap<String, String>>,
    artifact_target_abis: RwLock<HashMap<String, (String, String)>>,
    artifact_wasm_extensions: RwLock<HashMap<String, WasmBundleExtension>>,
    native_abi_table: Arc<NativeAbiTable>,
    c_abi_executor: Arc<CAbiExecutor>,
    wasm_executor: Arc<WasmtimeExecutor>,
    js_handler: RwLock<Option<Arc<JsArtifactHandlerFn>>>,
    stabby_unload_policy: StabbyUnloadPolicy,
    c_abi_unload_policy: CAbiUnloadPolicy,
    bundle_policy: RwLock<BundleSelectionPolicy>,
    host_env: Arc<HostRuntimeEnv>,
}

impl UnifiedArtifactResolver {
    /// Construct a new unified resolver with shared `NativeAbiTable`,
    /// `CAbiExecutor`, `WasmtimeExecutor`, and a default fail-closed [`HostRuntimeEnv`].
    pub fn new() -> Result<Self, ArtifactRoutingError> {
        Self::with_host_env(HostRuntimeEnv::new())
    }

    /// Construct a new unified resolver backed by an explicit host-owned [`HostRuntimeEnv`].
    pub fn with_host_env(host_env: Arc<HostRuntimeEnv>) -> Result<Self, ArtifactRoutingError> {
        let wasm_executor =
            WasmtimeExecutor::new().map_err(|err| ArtifactRoutingError::WasmEngineInit {
                message: err.to_string(),
            })?;
        Ok(Self {
            static_factories: RwLock::new(HashMap::new()),
            artifact_paths: RwLock::new(HashMap::new()),
            artifact_checkers: RwLock::new(HashMap::new()),
            artifact_plugin_ids: RwLock::new(HashMap::new()),
            artifact_target_abis: RwLock::new(HashMap::new()),
            artifact_wasm_extensions: RwLock::new(HashMap::new()),
            native_abi_table: Arc::new(NativeAbiTable::new()),
            c_abi_executor: Arc::new(CAbiExecutor::new()),
            wasm_executor: Arc::new(wasm_executor),
            js_handler: RwLock::new(None),
            stabby_unload_policy: StabbyUnloadPolicy::RetainMapping,
            c_abi_unload_policy: CAbiUnloadPolicy::RetainMapping,
            bundle_policy: RwLock::new(BundleSelectionPolicy::PreferWasm),
            host_env,
        })
    }

    /// Return the shared host-owned [`HostRuntimeEnv`].
    #[must_use]
    pub fn host_env(&self) -> &Arc<HostRuntimeEnv> {
        &self.host_env
    }

    /// Return the host-owned [`PermissionPolicyInterner`].
    #[must_use]
    pub fn permission_interner(&self) -> &Arc<PermissionPolicyInterner> {
        self.host_env.permission_interner()
    }

    /// Return the host-owned [`ExecutorMetrics`].
    #[must_use]
    pub fn executor_metrics(&self) -> &Arc<ExecutorMetrics> {
        self.host_env.metrics()
    }

    /// Return the number of `embedded_bun` runtime domains started (`0` when no JS/TS plugins
    /// have been loaded).
    #[must_use]
    pub fn embedded_bun_domains_started(&self) -> usize {
        self.host_env.embedded_bun_domains_started()
    }

    /// Attach a hash-addressed [`RuntimeStore`] for `runtime_deps` preloading before native `dlopen`.
    #[must_use]
    pub fn with_runtime_store(self, store: Arc<RuntimeStore>) -> Self {
        self.host_env.set_runtime_store(store);
        self
    }

    /// Return the configured [`RuntimeStore`], if any.
    pub fn runtime_store(&self) -> Option<Arc<RuntimeStore>> {
        self.host_env.runtime_store()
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
        self.host_env.set_permission_store(store, container_root);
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

    /// Register or clear a parsed [`WasmBundleExtension`] for `key` (used by
    /// hot-reload staging so staged Wasm copies preserve `hibernatable`,
    /// `max_memory_bytes`, and `cache_compiled_module`).
    pub fn register_wasm_extension(&self, key: &str, ext: Option<WasmBundleExtension>) {
        let mut map = self.artifact_wasm_extensions.write();
        match ext {
            Some(ext) => {
                map.insert(key.to_owned(), ext);
            }
            None => {
                map.remove(key);
            }
        }
    }

    /// Register a custom JS/TS artifact handler invoked whenever a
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

    /// Return the shared zero-serialization [`NativeAbiTable`].
    pub fn native_abi_table(&self) -> &Arc<NativeAbiTable> {
        &self.native_abi_table
    }

    pub(crate) fn container_root(&self) -> Option<PathBuf> {
        self.host_env.permission_config().map(|(_, root)| root)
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
        self.wasm_executor.live_store_count() + self.c_abi_executor.live_instance_count()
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

    /// Validates and builds a [`cordis_core::InjectSpec`] from declarative [`InjectEntry`] items.
    pub fn try_build_inject_spec(
        entries: &[InjectEntry],
    ) -> Result<InjectSpec, ArtifactRoutingError> {
        let mut spec = InjectSpec::none();
        for entry in entries {
            let name = match entry {
                InjectEntry::Required(name) | InjectEntry::Configured { service: name, .. } => {
                    name.as_str()
                }
            };
            if name.trim().is_empty() || name.contains('\0') {
                return Err(ArtifactRoutingError::InvalidInject {
                    reason: format!(
                        "inject service name `{name}` must be non-empty and contain no NUL bytes"
                    ),
                });
            }
            spec = spec.require(name.to_owned());
        }
        Ok(spec)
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
        let selected_wasm_ext: Option<WasmBundleExtension>;

        let bundle_policy = *self.bundle_policy.read();
        let (permission_store, container_root) = match self.host_env.permission_config() {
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
                compiled_checker = Some(prepare_container_and_checker_with_interner(
                    store,
                    self.host_env.permission_interner(),
                    container_root,
                    &bundle.plugin_id,
                    &bundle.permissions,
                )?);
            }
            bundle_plugin_id = Some(bundle.plugin_id);
            selected_runtime_deps = selected.artifact.runtime_deps.clone();
            selected_target_abi = Some((selected.artifact.target, selected.artifact.abi));
            selected_wasm_ext = selected.wasm_extension;
            verified_bytes = Some(selected.bytes);
            selected.resolved_path
        } else {
            selected_target_abi = self.artifact_target_abis.read().get(&key).cloned();
            selected_wasm_ext = self.artifact_wasm_extensions.read().get(&key).cloned();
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
        let config_bytes =
            serde_json::to_vec(request.config()).map_err(|source| {
                ArtifactRoutingError::ConfigSerialize {
                    key: key.clone(),
                    source,
                }
            })?;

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
                let compiled_checker = ensure_default_checker(
                    compiled_checker,
                    permission_store.as_ref(),
                    self.host_env.permission_interner(),
                    container_root.as_deref(),
                    effective_id,
                )?;
                let authority = compiled_checker
                    .map(|checker| Arc::new(PluginAuthority::new(checker)))
                    .unwrap_or_else(|| self.host_env.default_restricted_authority(effective_id));
                let staged = verified_bytes
                    .as_deref()
                    .map(|bytes| stage_verified_native_bytes(bytes, &path))
                    .transpose()?;
                let load_path = staged
                    .as_ref()
                    .map_or(path.as_path(), StagedNativeArtifact::path);
                let runtime_store = self.host_env.runtime_store();
                let prepared = prepare_stabby_executor(
                    StabbyLoadSource::Path(load_path),
                    &path,
                    self.stabby_unload_policy,
                    &self.native_abi_table,
                    authority,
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
                let compiled_checker = ensure_default_checker(
                    compiled_checker,
                    permission_store.as_ref(),
                    self.host_env.permission_interner(),
                    container_root.as_deref(),
                    effective_id,
                )?;
                let authority = compiled_checker
                    .map(|checker| Arc::new(PluginAuthority::new(checker)))
                    .unwrap_or_else(|| self.host_env.default_restricted_authority(effective_id));
                let staged = verified_bytes
                    .as_deref()
                    .map(|bytes| stage_verified_native_bytes(bytes, &path))
                    .transpose()?;
                let load_path = staged
                    .as_ref()
                    .map_or(path.as_path(), StagedNativeArtifact::path);
                let runtime_store = self.host_env.runtime_store();
                let prepared = prepare_c_abi_executor(
                    &self.c_abi_executor,
                    &key,
                    load_path,
                    &path,
                    self.c_abi_unload_policy,
                    authority,
                    runtime_store.as_ref(),
                    selected_runtime_deps.as_ref(),
                    config_bytes,
                    request.inject(),
                )?;
                // `CAbiExecutor` stages its own private copy during `prepare()` and closes
                // the input before `dlopen`.
                drop(staged);
                Ok(Some(prepared))
            }
            ArtifactKind::WasmComponent | ArtifactKind::CoreWasmModule => {
                let compiled_checker = ensure_default_checker(
                    compiled_checker,
                    permission_store.as_ref(),
                    self.host_env.permission_interner(),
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
                    let container_dirs = checker.grant().container_dirs().clone();
                    let authority = Arc::new(PluginAuthority::new(checker));
                    def = def.with_authority(authority);
                    if !container_dirs.data_dir.as_os_str().is_empty() {
                        def = def.with_container_dirs(container_dirs);
                    }
                } else {
                    // Fail-closed default: `PermissionPreset::Restricted` with no preopen dirs.
                    def = def.with_authority(
                        self.host_env.default_restricted_authority(effective_id),
                    );
                }
                if let Some(ref ext) = selected_wasm_ext {
                    def = def.with_bundle_extension(ext);
                }
                if !request.inject().is_empty() {
                    def = def.with_inject(vec![Self::try_build_inject_spec(request.inject())?]);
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
                if let Some(handler) = self.js_handler.read().clone() {
                    let prepared =
                        handler(&path, request).map_err(|err| ArtifactRoutingError::JsLoad {
                            path: path.clone(),
                            message: err.to_string(),
                        })?;
                    return Ok(Some(prepared));
                }
                #[cfg(all(feature = "embedded-bun", target_os = "linux"))]
                if let Some((lazy_domain, projections, activate, retire)) =
                    self.host_env.embedded_bun_domain()
                {
                    let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                    let exec = Arc::new(LazyEmbeddedBunExecutor {
                        lazy_domain,
                        projections,
                        activate,
                        retire,
                    });
                    let plugin = cordis_executor::ForeignPlugin::new(request.resolve_key().to_owned(), exec);
                    let worker_cfg = cordis_executor::embedded_bun::WorkerConfig {
                        module: canonical,
                        config: Some(request.config().clone()),
                        config_source: None,
                        loader_occurrence: None,
                    };
                    let input =
                        plugin
                            .prepare(worker_cfg)
                            .map_err(|err| ArtifactRoutingError::JsLoad {
                                path: path.clone(),
                                message: err.to_string(),
                            })?;
                    let mut prepared = PreparedPlugin::from_input(plugin, input);
                    if !request.inject().is_empty() {
                        prepared = prepared
                            .with_inject_overlay(Self::try_build_inject_spec(request.inject())?);
                    }
                    return Ok(Some(prepared));
                }
                Err(ArtifactRoutingError::JsRuntimeUnavailable {
                    path,
                    reason: "no embedded_bun domain or JS handler configured; JS/TS plugins require the lazy embedded_bun runtime".to_owned(),
                })
            }
        }
    }
}

#[cfg(all(feature = "embedded-bun", target_os = "linux"))]
struct LazyEmbeddedBunExecutor {
    lazy_domain: Arc<cordis_executor::LazyRuntimeDomain<cordis_executor::embedded_bun::Domain>>,
    projections: Arc<cordis_executor::embedded_bun::WorkerProjections>,
    activate: &'static std::ffi::CStr,
    retire: &'static std::ffi::CStr,
}

#[cfg(all(feature = "embedded-bun", target_os = "linux"))]
struct LazyEmbeddedBunInstance {
    lazy_domain: Arc<cordis_executor::LazyRuntimeDomain<cordis_executor::embedded_bun::Domain>>,
    projections: Arc<cordis_executor::embedded_bun::WorkerProjections>,
    activate: &'static std::ffi::CStr,
    retire: &'static std::ffi::CStr,
    config: cordis_executor::embedded_bun::WorkerConfig,
    // Declare `inner` before `lease` so drop order always releases the worker
    // instance before decrementing the runtime domain lease count.
    inner: Option<cordis_executor::embedded_bun::WorkerInstance>,
    lease: Option<cordis_executor::DomainLease<cordis_executor::embedded_bun::Domain>>,
}

#[cfg(all(feature = "embedded-bun", target_os = "linux"))]
impl cordis_executor::PluginExecutor for LazyEmbeddedBunExecutor {
    type Config = cordis_executor::embedded_bun::WorkerConfig;
    type Definition = cordis_executor::embedded_bun::WorkerConfig;
    type Instance = LazyEmbeddedBunInstance;
    type Error = cordis_executor::embedded_bun::WorkerError;

    fn prepare(&self, config: Self::Config) -> Result<Self::Definition, Self::Error> {
        if !config.module.is_absolute() || config.module.to_str().is_none() {
            return Err(cordis_executor::embedded_bun::WorkerError::InvalidModule);
        }
        Ok(config)
    }

    fn instantiate<'a>(
        &'a self,
        definition: Self::Definition,
    ) -> cordis_executor::ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        let lazy_domain = Arc::clone(&self.lazy_domain);
        let projections = Arc::clone(&self.projections);
        let activate = self.activate;
        let retire = self.retire;
        Box::pin(async move {
            Ok(LazyEmbeddedBunInstance {
                lazy_domain,
                projections,
                activate,
                retire,
                config: definition,
                inner: None,
                lease: None,
            })
        })
    }
}

#[cfg(all(feature = "embedded-bun", target_os = "linux"))]
impl cordis_executor::ForeignInstance for LazyEmbeddedBunInstance {
    type Error = cordis_executor::embedded_bun::WorkerError;

    fn activate<'a>(
        &'a mut self,
        context: cordis_executor::ForeignContext,
    ) -> cordis_executor::ExecutorFuture<'a, Result<(), Self::Error>> {
        Box::pin(async move {
            let lease = self.lazy_domain.acquire().await?;
            let worker = cordis_executor::embedded_bun::WorkerExecutor::new(
                Arc::clone(lease.domain()),
                Arc::clone(&self.projections),
                self.activate,
                self.retire,
            );
            use cordis_executor::PluginExecutor as _;
            let def = worker.prepare(self.config.clone())?;
            let inner = worker.instantiate(def).await?;
            // Store `lease` and `inner` BEFORE calling `activate` so if JS activation
            // fails after binding a projection, `close()` still retires the generation.
            self.lease = Some(lease);
            self.inner = Some(inner);
            self.inner
                .as_mut()
                .expect("inner just stored")
                .activate(context)
                .await?;
            Ok(())
        })
    }

    fn close(self) -> cordis_executor::ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async move {
            let _lease = self.lease;
            if let Some(inner) = self.inner {
                inner.close().await?;
            }
            Ok(())
        })
    }
}

pub(crate) fn ensure_default_checker(
    compiled_checker: Option<Arc<PermissionChecker>>,
    permission_store: Option<&Arc<parking_lot::RwLock<HostPermissionStore>>>,
    interner: &Arc<PermissionPolicyInterner>,
    container_root: Option<&Path>,
    effective_id: &str,
) -> Result<Option<Arc<PermissionChecker>>, ArtifactRoutingError> {
    if compiled_checker.is_some() {
        return Ok(compiled_checker);
    }
    if let (Some(store), Some(container_root)) = (permission_store, container_root) {
        let default_entitlements = cordis_permissions_contract::PermissionEntitlements::default();
        return Ok(Some(prepare_container_and_checker_with_interner(
            store,
            interner,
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
/// Shared `CAbiExecutor` preparation used by both `UnifiedArtifactResolver`
/// and `HotReloadController`, preserving `runtime_deps` preloading, mandatory
/// `PluginAuthority`, and `InjectSpec` handling across both paths.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_c_abi_executor(
    c_abi_executor: &CAbiExecutor,
    key: &str,
    load_path: &Path,
    display_path: &Path,
    unload_policy: CAbiUnloadPolicy,
    authority: Arc<PluginAuthority>,
    runtime_store: Option<&Arc<RuntimeStore>>,
    runtime_deps: Option<&RuntimeDeps>,
    config_bytes: Vec<u8>,
    inject: &[InjectEntry],
) -> Result<PreparedPlugin, ArtifactRoutingError> {
    let preloaded_runtime = match (runtime_deps, runtime_store) {
        (Some(deps), Some(store)) => {
            Some(
                store
                    .preload(deps)
                    .map_err(|err| ArtifactRoutingError::CAbiLoad {
                        path: display_path.to_path_buf(),
                        message: format!("failed to preload runtime_deps: {err}"),
                    })?,
            )
        }
        (Some(_), None) => {
            return Err(ArtifactRoutingError::RuntimeStoreMissing {
                path: display_path.to_path_buf(),
            });
        }
        (None, _) => None,
    };
    let mut def = CAbiDefinition::from_path(key, load_path)
        .with_config_bytes(config_bytes)
        .with_unload_policy(unload_policy)
        .with_authority(authority);
    if let Some(runtime) = preloaded_runtime {
        def = def.with_preloaded_runtime(runtime);
    }
    if !inject.is_empty() {
        def = def.with_inject(UnifiedArtifactResolver::try_build_inject_spec(inject)?);
    }
    let plugin = c_abi_executor.plugin(def.name.clone(), def.inject.clone());
    let input = plugin
        .prepare(def)
        .map_err(|err| ArtifactRoutingError::CAbiLoad {
            path: display_path.to_path_buf(),
            message: err.to_string(),
        })?;
    Ok(PreparedPlugin::from_input(plugin, input))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_stabby_executor(
    source: StabbyLoadSource<'_>,
    display_path: &Path,
    unload_policy: StabbyUnloadPolicy,
    native_abi_table: &Arc<NativeAbiTable>,
    authority: Arc<PluginAuthority>,
    runtime_store: Option<&Arc<RuntimeStore>>,
    runtime_deps: Option<&RuntimeDeps>,
    config: serde_json::Value,
    inject: &[InjectEntry],
) -> Result<PreparedPlugin, ArtifactRoutingError> {
    let preloaded = match (runtime_deps, runtime_store) {
        (Some(deps), Some(store)) => {
            Some(
                store
                    .preload(deps)
                    .map_err(|err| ArtifactRoutingError::StabbyLoad {
                        path: display_path.to_path_buf(),
                        message: format!("failed to preload runtime_deps: {err}"),
                    })?,
            )
        }
        (Some(_), None) => {
            return Err(ArtifactRoutingError::RuntimeStoreMissing {
                path: display_path.to_path_buf(),
            });
        }
        (None, _) => None,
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
            .with_native_abi_table(Arc::clone(native_abi_table))
            .with_authority(authority),
    );
    let mut plugin = exec.as_plugin();
    if !inject.is_empty() {
        let mut spec = UnifiedArtifactResolver::try_build_inject_spec(inject)?;
        for name in exec.inject() {
            spec = spec.require(name);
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

/// Validates `plugin_id` internally and creates confined (`O_NOFOLLOW`, `0o700`) per-plugin
/// container directories (`data`, `cache`, `tmp`) under `container_root/<plugin_id>`.
pub(crate) fn prepare_container_dirs(
    container_root: &Path,
    plugin_id: &str,
) -> Result<ContainerDirs, (PathBuf, std::io::Error)> {
    validate_plugin_id(plugin_id).map_err(|reason| {
        (
            container_root.to_path_buf(),
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid plugin_id `{plugin_id}`: {reason}"),
            ),
        )
    })?;
    let plugin_seg = SafeRelPath::parse(plugin_id).map_err(|err| {
        (
            container_root.to_path_buf(),
            std::io::Error::new(std::io::ErrorKind::InvalidInput, err.to_string()),
        )
    })?;
    if plugin_seg.as_path().components().count() != 1 {
        return Err((
            container_root.to_path_buf(),
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("plugin_id `{plugin_id}` must be a single path segment"),
            ),
        ));
    }
    safe_fs::ensure_private_dir(container_root)
        .map_err(|source| (container_root.to_path_buf(), source))?;
    let mk_sub = |sub: &str| -> Result<PathBuf, (PathBuf, std::io::Error)> {
        let rel = SafeRelPath::parse(&format!("{plugin_id}/{sub}")).map_err(|err| {
            (
                container_root.to_path_buf(),
                std::io::Error::new(std::io::ErrorKind::InvalidInput, err.to_string()),
            )
        })?;
        safe_fs::mkdir_confined(container_root, &rel).map_err(|err| match err {
            safe_fs::SafeFsError::Io { path, source } => (path, source),
            other => (
                container_root.join(plugin_id).join(sub),
                std::io::Error::new(std::io::ErrorKind::InvalidInput, other.to_string()),
            ),
        })
    };
    Ok(ContainerDirs {
        data_dir: mk_sub("data")?,
        cache_dir: mk_sub("cache")?,
        tmp_dir: mk_sub("tmp")?,
    })
}

/// Validates `plugin_id`, creates its confined container directories, and compiles a
/// [`PermissionChecker`] from `store` and `entitlements` (interned via `interner`).
pub(crate) fn prepare_container_and_checker_with_interner(
    store: &RwLock<HostPermissionStore>,
    interner: &Arc<PermissionPolicyInterner>,
    container_root: &Path,
    plugin_id: &str,
    entitlements: &cordis_permissions_contract::PermissionEntitlements,
) -> Result<Arc<PermissionChecker>, ArtifactRoutingError> {
    validate_plugin_id(plugin_id).map_err(|reason| {
        ArtifactRoutingError::Permission(PermissionHostError::Compile(
            cordis_permissions::PermissionError::InvalidManifest {
                plugin_id: plugin_id.to_owned(),
                reason: reason.to_owned(),
            },
        ))
    })?;
    let dirs = prepare_container_dirs(container_root, plugin_id)
        .map_err(|(path, source)| ArtifactRoutingError::Io { path, source })?;
    let authority = store
        .read()
        .compile_authority(interner, plugin_id, entitlements, dirs)?;
    Ok(Arc::clone(authority.checker_arc()))
}

/// Validates `plugin_id`, creates its confined container directories, and compiles a
/// [`PermissionChecker`] from `store` and `entitlements`.
pub(crate) fn prepare_container_and_checker(
    store: &RwLock<HostPermissionStore>,
    container_root: &Path,
    plugin_id: &str,
    entitlements: &cordis_permissions_contract::PermissionEntitlements,
) -> Result<Arc<PermissionChecker>, ArtifactRoutingError> {
    validate_plugin_id(plugin_id).map_err(|reason| {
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

    #[test]
    fn js_routing_returns_unavailable_with_zero_embedded_bun_domains_started() {
        let dir = tempfile::TempDir::new().expect("create tempdir");
        let js_file = dir.path().join("plugin.mjs");
        std::fs::write(&js_file, "export default { name: 'demo' };").expect("write js");

        let resolver = UnifiedArtifactResolver::new().expect("create resolver");
        assert_eq!(resolver.embedded_bun_domains_started(), 0);
        resolver.register_artifact_path("js.demo", &js_file);

        let mut entry = PluginEntry::new(serde_json::json!({}));
        entry.key = Some("js.demo".to_owned());
        let err = match resolver.resolve(PluginRequest::from_entry(&entry)) {
            Err(err) => err,
            Ok(_) => panic!("unconfigured JS runtime must fail closed with JsRuntimeUnavailable"),
        };
        assert!(
            matches!(err, ArtifactRoutingError::JsRuntimeUnavailable { .. }),
            "expected JsRuntimeUnavailable, got {err:?}"
        );
        assert_eq!(resolver.embedded_bun_domains_started(), 0);
    }

    #[test]
    fn host_runtime_env_defaults_fail_closed_and_prepare_container_dirs_rejects_traversal() {
        let env = HostRuntimeEnv::new();
        assert_eq!(env.default_preset(), PermissionPreset::Restricted);
        assert_eq!(env.embedded_bun_domains_started(), 0);
        assert!(env.runtime_store().is_none());

        let auth = env.default_restricted_authority("plugin.demo");
        assert_eq!(auth.checker().grant().preset(), PermissionPreset::Restricted);
        assert!(auth.container_dirs().data_dir.as_os_str().is_empty());

        let root = tempfile::TempDir::new().expect("tempdir");
        assert!(prepare_container_dirs(root.path(), "../escape").is_err());
        assert!(prepare_container_dirs(root.path(), "a/b").is_err());
        let dirs = prepare_container_dirs(root.path(), "valid.plugin")
            .expect("valid plugin_id must create confined container dirs");
        assert!(dirs.data_dir.is_dir());
        assert!(dirs.cache_dir.is_dir());
        assert!(dirs.tmp_dir.is_dir());

        let bad_inject = vec![InjectEntry::Required(String::new())];
        assert!(matches!(
            UnifiedArtifactResolver::try_build_inject_spec(&bad_inject),
            Err(ArtifactRoutingError::InvalidInject { .. })
        ));
    }
}
