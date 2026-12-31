//! Canonical Cordis plugin bundle schema, confined `safe_fs`, pluggable runtime fetchers,
//! and hash-addressed `RuntimeStore`.
//!
//! This crate is a Level-1 workspace foundation with **zero** `cordis-permissions`,
//! **zero** `tokio`, **zero** `wasmtime`, and **zero** `stabby` dependencies.

pub mod fetcher;
pub mod runtime_store;
pub mod safe_fs;
pub mod schema;
pub mod types;

#[cfg(feature = "http-fetch")]
pub use fetcher::HttpRuntimeFetcher;
pub use fetcher::{
    DEFAULT_FETCH_CONNECT_TIMEOUT, DEFAULT_FETCH_READ_TIMEOUT, DEFAULT_MAX_FETCH_BYTES,
    DEFAULT_MAX_REDIRECTS, DenyAllUrlPolicy, FetchError, LocalMirrorFetcher, PublicIpOnlyPolicy,
    RuntimeFetcher, UrlAccessPolicy, is_non_public_ip,
};
pub use runtime_store::{
    AbiHashInputs, GcReport, RUNTIME_ARCHIVE_MAGIC, RUNTIME_ARCHIVE_VERSION, RuntimeArchive,
    RuntimeCacheKey, RuntimeDeps, RuntimeStore, RuntimeStoreError, SdkMetaCrateEntry,
    SdkMetaManifest, read_elf_soname, verify_elf_soname,
};
pub use safe_fs::{
    ConfinedDir, FileStamp, OwnershipPolicy, SafeFsError, SymlinkPolicy, create_private_dir,
    create_private_temp_dir, create_private_temp_dir_in, ensure_parent_dirs_nofollow,
    ensure_private_dir, mkdir_confined, open_confined_dir, open_confined_file, open_dir_nofollow,
    open_regular_file, read_confined_file_bounded, read_confined_target_bounded,
    read_confined_target_utf8_bounded, read_open_file_bounded, read_regular_file_bounded,
    read_regular_file_utf8_bounded, verify_open_dir_security, verify_open_file_security,
    write_confined_target, write_file_atomic,
};
pub use schema::{
    ArtifactEntry, ArtifactKind, BUNDLE_SCHEMA_VERSION, BundleError, BundleManifest,
    DEFAULT_WASM_MEMORY_CAP_BYTES, MAX_BUNDLE_ARTIFACT_BYTES, MAX_BUNDLE_MANIFEST_BYTES,
    MAX_WASM_LINEAR_MEMORY_BYTES, MIN_WASM_MEMORY_CAP_BYTES, WASM_GUEST_OPT_LEVEL,
    WASM_GUEST_STACK_SIZE_BYTES, WasmBundleExtension, validate_abi_for_target,
    validate_semver_version,
};
pub use types::{
    DEFAULT_HOST_COMPAT, HOST_TARGET_TRIPLE, HexStr64, HostCompatReq, SafeRelPath, Sha256Digest,
    Sha256DigestParseError, TargetTriple, TypeValidationError, encode_lower_hex, serde_bare_hex,
    sha256_of, validate_abi_hash,
};
