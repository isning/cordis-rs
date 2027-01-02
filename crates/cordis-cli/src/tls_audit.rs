//! Post-link TLS destructor symbol audit for `ABI_FLAG_SAFE_UNLOAD` native
//! plugins (`--shared-std` / `--shared-runtime`).
//!
//! Unloading a native dynamic library (`dlclose` / `FreeLibrary`) that has
//! registered a `Drop`-bearing `thread_local!` destructor targeting code inside
//! the plugin's own `.text` segment causes deterministic use-after-free when
//! any thread exits later.
//!
//! This module inspects linked ELF, Mach-O, and PE binaries using `object` and
//! `rustc-demangle`, rejecting any binary that imports or defines:
//! - Demangled Rust `std::sys::thread_local::destructors::*` registrars
//! - Raw platform/C++ TLS destructor registrars:
//!   - `__cxa_thread_atexit`
//!   - `__cxa_thread_atexit_impl`
//!   - `_tlv_atexit`
//!   - `pthread_key_create`
//!   - `FlsAlloc`

use std::collections::BTreeSet;
use std::fmt;

use object::{BinaryFormat, Object, ObjectSymbol};

/// Prefix of Rust `std` internal TLS destructor registration symbols across all
/// targets (`linux_like::register`, `list::register`, etc.).
pub const FORBIDDEN_RUST_TLS_PREFIX: &str = "std::sys::thread_local::destructors::";

/// Raw platform / C++ ABI TLS destructor registration symbols forbidden in
/// `ABI_FLAG_SAFE_UNLOAD` plugins.
pub const FORBIDDEN_RAW_TLS_SYMBOLS: &[&str] = &[
    "__cxa_thread_atexit",
    "__cxa_thread_atexit_impl",
    "_tlv_atexit",
    "pthread_key_create",
    "tss_create",
    "FlsAlloc",
];

/// A single forbidden TLS destructor registration symbol discovered in a linked
/// native plugin binary.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct TlsAuditViolation {
    /// Raw symbol or import name recorded in the binary.
    pub raw_symbol: String,
    /// Demangled Rust symbol name, if Rust demangling succeeded.
    pub demangled: Option<String>,
    /// Human-readable reason explaining why this symbol is forbidden.
    pub reason: String,
}

impl fmt::Display for TlsAuditViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.demangled {
            Some(demangled) => write!(f, "{} (`{}`) — {}", demangled, self.raw_symbol, self.reason),
            None => write!(f, "`{}` — {}", self.raw_symbol, self.reason),
        }
    }
}

/// Summary returned when a binary passes the post-link TLS symbol audit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsAuditReport {
    /// Detected object format (`"elf"`, `"mach-o"`, `"pe"`, etc.).
    pub format: &'static str,
    /// Total number of symbols and imports inspected.
    pub inspected_symbols: usize,
}

/// Error returned when a binary cannot be parsed or fails the TLS symbol audit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TlsAuditError {
    /// Failed to read or parse the binary as ELF, Mach-O, or PE.
    Parse(String),
    /// One or more forbidden TLS destructor registration symbols were found.
    ForbiddenTlsSymbols {
        /// Detected object format (`"elf"`, `"mach-o"`, `"pe"`, etc.).
        format: &'static str,
        /// Deterministically sorted list of offending symbols.
        violations: Vec<TlsAuditViolation>,
    },
}

impl fmt::Display for TlsAuditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(msg) => write!(f, "failed to parse native binary for TLS audit: {msg}"),
            Self::ForbiddenTlsSymbols { format, violations } => {
                writeln!(
                    f,
                    "post-link TLS symbol audit failed ({format}): found {} forbidden TLS destructor symbol(s) incompatible with ABI_FLAG_SAFE_UNLOAD:",
                    violations.len()
                )?;
                for v in violations {
                    writeln!(f, "  - {v}")?;
                }
                write!(
                    f,
                    "Remove Drop-bearing `thread_local!` / blocking Tokio / parking_lot_core / rkyv std arena usage, or opt out via `#[cordis_plugin(safe_unload = false)]`."
                )
            }
        }
    }
}

impl std::error::Error for TlsAuditError {}

/// Strips ELF symbol version suffixes (e.g. `@GLIBC_2.18` or `@@GLIBC_2.2.5`).
fn strip_symbol_version(name: &str) -> &str {
    name.split('@').next().unwrap_or(name)
}

/// Checks whether a single raw symbol or import name matches any forbidden TLS
/// destructor registrar (raw C/platform symbol or demangled Rust symbol).
pub fn check_symbol_name(raw_name: &str) -> Option<TlsAuditViolation> {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return None;
    }

    let base = strip_symbol_version(trimmed);

    // Strip common platform import/linkage prefixes (`__imp_`, single leading `_` on Mach-O/COFF)
    // while keeping the original `base` so `_tlv_atexit` matches both `_tlv_atexit` and `__tlv_atexit`.
    let without_imp = base.strip_prefix("__imp_").unwrap_or(base);
    let without_leading_underscore = without_imp.strip_prefix('_').unwrap_or(without_imp);

    for &forbidden in FORBIDDEN_RAW_TLS_SYMBOLS {
        if base == forbidden || without_imp == forbidden || without_leading_underscore == forbidden
        {
            return Some(TlsAuditViolation {
                raw_symbol: trimmed.to_owned(),
                demangled: None,
                reason: format!(
                    "raw TLS destructor registrar `{forbidden}` is unsafe across `dlclose`"
                ),
            });
        }
    }

    // Attempt Rust symbol demangling (both legacy and v0 schemes), deduplicating
    // candidate slices before invoking `rustc_demangle::try_demangle`.
    let mut seen: [&str; 3] = [""; 3];
    let mut seen_len = 0usize;
    for candidate in [base, without_imp, without_leading_underscore] {
        if candidate.is_empty() || seen[..seen_len].contains(&candidate) {
            continue;
        }
        seen[seen_len] = candidate;
        seen_len += 1;
        if let Ok(demangled) = rustc_demangle::try_demangle(candidate) {
            let formatted = format!("{demangled:#}");
            if formatted.contains(FORBIDDEN_RUST_TLS_PREFIX) {
                return Some(TlsAuditViolation {
                    raw_symbol: trimmed.to_owned(),
                    demangled: Some(formatted),
                    reason: format!(
                        "Rust std TLS destructor registrar (`{FORBIDDEN_RUST_TLS_PREFIX}*`) is unsafe across `dlclose`"
                    ),
                });
            }
        }
    }

    None
}

fn format_label(format: BinaryFormat) -> &'static str {
    match format {
        BinaryFormat::Elf => "elf",
        BinaryFormat::MachO => "mach-o",
        BinaryFormat::Pe => "pe",
        BinaryFormat::Coff => "coff",
        BinaryFormat::Wasm => "wasm",
        BinaryFormat::Xcoff => "xcoff",
        _ => "unknown",
    }
}

/// Audits an in-memory ELF, Mach-O, or PE binary for forbidden TLS destructor
/// registration symbols across dynamic symbols, static symbol tables, and
/// platform import tables. Fails closed on corrupt symbol/import entries.
fn audit_single_object_slice(
    bytes: &[u8],
    inspected_symbols: &mut usize,
    violations: &mut BTreeSet<TlsAuditViolation>,
) -> Result<&'static str, TlsAuditError> {
    let file = object::File::parse(bytes).map_err(|e| TlsAuditError::Parse(e.to_string()))?;
    let format = format_label(file.format());

    if !matches!(
        file.format(),
        BinaryFormat::Elf | BinaryFormat::MachO | BinaryFormat::Pe | BinaryFormat::Coff
    ) {
        return Err(TlsAuditError::Parse(format!(
            "unsupported binary format `{format}` (expected ELF, Mach-O, or PE)"
        )));
    }

    for sym in file.dynamic_symbols() {
        let name_bytes = sym
            .name_bytes()
            .map_err(|e| TlsAuditError::Parse(format!("corrupt dynamic symbol name: {e}")))?;
        let name = std::str::from_utf8(name_bytes)
            .map_err(|e| TlsAuditError::Parse(format!("non-UTF-8 dynamic symbol name: {e}")))?;
        *inspected_symbols += 1;
        if let Some(v) = check_symbol_name(name) {
            violations.insert(v);
        }
    }

    for sym in file.symbols() {
        let name_bytes = sym
            .name_bytes()
            .map_err(|e| TlsAuditError::Parse(format!("corrupt symbol name: {e}")))?;
        let name = std::str::from_utf8(name_bytes)
            .map_err(|e| TlsAuditError::Parse(format!("non-UTF-8 symbol name: {e}")))?;
        *inspected_symbols += 1;
        if let Some(v) = check_symbol_name(name) {
            violations.insert(v);
        }
    }

    let imports = file
        .imports()
        .map_err(|e| TlsAuditError::Parse(format!("corrupt import table: {e}")))?;
    for import in imports {
        let name = std::str::from_utf8(import.name())
            .map_err(|e| TlsAuditError::Parse(format!("non-UTF-8 import name: {e}")))?;
        *inspected_symbols += 1;
        if let Some(v) = check_symbol_name(name) {
            violations.insert(v);
        }
    }

    Ok(format)
}

pub fn audit_binary_bytes(bytes: &[u8]) -> Result<TlsAuditReport, TlsAuditError> {
    use object::read::macho::{FatArch as _, MachOFatFile32, MachOFatFile64};

    let mut inspected_symbols = 0usize;
    let mut violations = BTreeSet::new();

    let format = match object::FileKind::parse(bytes) {
        Ok(object::FileKind::MachOFat32) => {
            let fat =
                MachOFatFile32::parse(bytes).map_err(|e| TlsAuditError::Parse(e.to_string()))?;
            if fat.arches().is_empty() {
                return Err(TlsAuditError::Parse("empty Mach-O fat archive".into()));
            }
            for arch in fat.arches() {
                let slice = arch
                    .data(bytes)
                    .map_err(|e| TlsAuditError::Parse(e.to_string()))?;
                audit_single_object_slice(slice, &mut inspected_symbols, &mut violations)?;
            }
            "mach-o"
        }
        Ok(object::FileKind::MachOFat64) => {
            let fat =
                MachOFatFile64::parse(bytes).map_err(|e| TlsAuditError::Parse(e.to_string()))?;
            if fat.arches().is_empty() {
                return Err(TlsAuditError::Parse("empty Mach-O fat64 archive".into()));
            }
            for arch in fat.arches() {
                let slice = arch
                    .data(bytes)
                    .map_err(|e| TlsAuditError::Parse(e.to_string()))?;
                audit_single_object_slice(slice, &mut inspected_symbols, &mut violations)?;
            }
            "mach-o"
        }
        _ => audit_single_object_slice(bytes, &mut inspected_symbols, &mut violations)?,
    };

    if !violations.is_empty() {
        return Err(TlsAuditError::ForbiddenTlsSymbols {
            format,
            violations: violations.into_iter().collect(),
        });
    }

    Ok(TlsAuditReport {
        format,
        inspected_symbols,
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    /// Reads and audits a native plugin binary at `path` for forbidden TLS
    /// destructor registration symbols.
    fn audit_binary_file(path: &Path) -> Result<TlsAuditReport, TlsAuditError> {
        let bytes = std::fs::read(path).map_err(|e| {
            TlsAuditError::Parse(format!("failed to read '{}': {e}", path.display()))
        })?;
        audit_binary_bytes(&bytes)
    }

    #[test]
    fn rejects_all_forbidden_raw_tls_registrars_across_platforms() {
        let forbidden_cases = [
            "__cxa_thread_atexit",
            "__cxa_thread_atexit@GLIBC_2.18",
            "__cxa_thread_atexit_impl",
            "__cxa_thread_atexit_impl@@GLIBC_2.18",
            "_tlv_atexit",
            "__tlv_atexit",
            "pthread_key_create",
            "pthread_key_create@GLIBC_2.2.5",
            "_pthread_key_create",
            "tss_create",
            "_tss_create",
            "FlsAlloc",
            "_FlsAlloc",
            "__imp_FlsAlloc",
        ];

        for sym in forbidden_cases {
            let violation = check_symbol_name(sym);
            assert!(
                violation.is_some(),
                "expected forbidden raw TLS symbol `{sym}` to be rejected"
            );
        }
    }

    #[test]
    fn rejects_demangled_rust_std_tls_destructor_registrars() {
        // Legacy Rust mangling for:
        // - std::sys::thread_local::destructors::linux_like::register
        // - std::sys::thread_local::destructors::list::register
        let legacy_linux =
            "_ZN3std3sys12thread_local11destructors10linux_like8register17h0123456789abcdefE";
        let legacy_list =
            "_ZN3std3sys12thread_local11destructors4list8register17hfedcba9876543210E";
        // Mach-O leading-underscore variant
        let macho_list =
            "__ZN3std3sys12thread_local11destructors4list8register17hfedcba9876543210E";
        // ELF versioned variant
        let versioned_linux = "_ZN3std3sys12thread_local11destructors10linux_like8register17h0123456789abcdefE@GLIBC_2.18";

        for sym in [legacy_linux, legacy_list, macho_list, versioned_linux] {
            let violation = check_symbol_name(sym)
                .unwrap_or_else(|| panic!("expected Rust TLS destructor `{sym}` to be rejected"));
            let demangled = violation
                .demangled
                .as_deref()
                .expect("expected demangled Rust symbol name");
            assert!(
                demangled.starts_with(FORBIDDEN_RUST_TLS_PREFIX),
                "unexpected demangled name: {demangled}"
            );
        }
    }

    #[test]
    fn accepts_clean_symbols_including_destructor_free_tls_get_addr() {
        let clean_cases = [
            "cordis_plugin_entry",
            "malloc",
            "free",
            "memcpy",
            "pthread_mutex_lock",
            "__tls_get_addr",
            "_ZN4core3ptr13drop_in_place17h0123456789abcdefE",
            "_ZN3std2io5stdio6_print17h0123456789abcdefE",
        ];

        for sym in clean_cases {
            assert!(
                check_symbol_name(sym).is_none(),
                "expected clean symbol `{sym}` to be accepted"
            );
        }
    }

    #[test]
    fn binary_object_corpus_rejects_malformed_headers_and_truncated_slices() {
        struct BinaryObjectCorpusCase {
            name: &'static str,
            bytes: Vec<u8>,
        }
        let cases = [
            BinaryObjectCorpusCase {
                name: "garbage",
                bytes: b"not-an-elf-binary".to_vec(),
            },
            BinaryObjectCorpusCase {
                name: "truncated_elf64_header",
                bytes: vec![0x7f, b'E', b'L', b'F', 2, 1, 1, 0, 0, 0, 0, 0],
            },
            BinaryObjectCorpusCase {
                name: "empty_macho_fat32",
                bytes: {
                    // 0xcafebabe big-endian, nfat_arch = 0
                    vec![0xca, 0xfe, 0xba, 0xbe, 0x00, 0x00, 0x00, 0x00]
                },
            },
            BinaryObjectCorpusCase {
                name: "truncated_macho_fat64",
                bytes: {
                    // 0xcafebabf big-endian, nfat_arch = 1, truncated arch entry
                    vec![0xca, 0xfe, 0xba, 0xbf, 0x00, 0x00, 0x00, 0x01, 0, 0]
                },
            },
            BinaryObjectCorpusCase {
                name: "truncated_pe_mz",
                bytes: b"MZ\x90\x00\x03\x00\x00\x00".to_vec(),
            },
            BinaryObjectCorpusCase {
                name: "wasm_magic_rejected",
                bytes: b"\0asm\x01\x00\x00\x00".to_vec(),
            },
        ];

        for case in cases {
            let err = audit_binary_bytes(&case.bytes)
                .expect_err(&format!("corpus case '{}' must fail closed", case.name));
            assert!(
                matches!(err, TlsAuditError::Parse(_)),
                "corpus case '{}': expected Parse error, got {err:?}",
                case.name
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn audits_real_compiled_elf_shared_libraries_clean_vs_forbidden() {
        mod fixtures {
            include!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../tests/support/fixtures.rs"
            ));
        }

        // 1. Clean ELF shared library with no TLS destructors.
        let clean_so = fixtures::fixture_dylib_path("tls_clean");
        let report = audit_binary_file(&clean_so).expect("clean ELF .so must pass TLS audit");
        assert_eq!(report.format, "elf");
        assert!(report.inspected_symbols > 0);

        // 2. Dirty ELF shared library referencing `pthread_key_create`.
        let dirty_pthread_so = fixtures::fixture_dylib_path("tls_dirty_pthread");
        let err = audit_binary_file(&dirty_pthread_so)
            .expect_err("ELF .so importing pthread_key_create must fail TLS audit");
        match err {
            TlsAuditError::ForbiddenTlsSymbols { format, violations } => {
                assert_eq!(format, "elf");
                assert!(
                    violations
                        .iter()
                        .any(|v| v.raw_symbol.contains("pthread_key_create")),
                    "expected pthread_key_create violation, got {violations:?}"
                );
            }
            other => panic!("expected ForbiddenTlsSymbols, got {other:?}"),
        }

        // 3. Dirty ELF shared library referencing a mangled Rust `std::sys::thread_local::destructors::linux_like::register` symbol.
        let dirty_rust_so = fixtures::fixture_dylib_path("tls_dirty_rust");

        let err = audit_binary_file(&dirty_rust_so)
            .expect_err("ELF .so referencing Rust TLS destructor must fail TLS audit");
        match err {
            TlsAuditError::ForbiddenTlsSymbols { format, violations } => {
                assert_eq!(format, "elf");
                assert!(
                    violations.iter().any(|v| {
                        v.demangled
                            .as_deref()
                            .is_some_and(|d| d.starts_with(FORBIDDEN_RUST_TLS_PREFIX))
                    }),
                    "expected demangled Rust TLS destructor violation, got {violations:?}"
                );
            }
            other => panic!("expected ForbiddenTlsSymbols, got {other:?}"),
        }
    }
}
