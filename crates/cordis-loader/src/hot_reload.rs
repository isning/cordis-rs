//! Safe dynamic plugin hot reload with versioned content-hashed staging,
//! full `FiberHandle` generation draining (`era_swap`), and safe native
//! shared-library unload policies.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use cordis_core::{Context, FiberHandle, PreparedPlugin};
use cordis_executor::{
    ExecutorMetrics, NativeUnloadPolicy, RuntimeDeps, StagedFileLease, WasmBundleExtension,
};
use cordis_permissions::{PermissionChecker, PermissionGrant, PermissionLockEntry};
use parking_lot::{Mutex as SyncMutex, RwLock};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::{Notify, Semaphore};

const LIFECYCLE_READ_PERMITS: u32 = 1 << 20;

use crate::bundle_routing::{
    BundleRoutingError, BundleSelectionPolicy, HostBundleManifest, MAX_BUNDLE_ARTIFACT_BYTES,
    read_regular_file_bounded_nofollow,
};
use crate::permissions_host::{
    HostPermissionStore, PermissionHostError, ensure_native_load_allowed_for,
    lock_entry_from_entitlements,
};
use crate::plan::{InjectEntry, PluginEntry};
use crate::resolver::{PluginRequest, PluginResolver};
use crate::routing::{
    ArtifactKind, ArtifactRoutingError, StabbyLoadSource, UnifiedArtifactResolver,
    detect_artifact_kind, detect_artifact_kind_from_bytes, ensure_default_checker,
    locate_bundle_file, prepare_c_abi_executor, prepare_container_and_checker,
    prepare_container_dirs, prepare_stabby_executor, validate_bundle_target_matches_kind,
};

#[cfg(unix)]
fn current_euid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: `geteuid(2)` is an infallible POSIX syscall with no preconditions.
    unsafe { geteuid() }
}

/// Structured error returned during artifact staging or dynamic hot reload.
#[derive(Debug, Error)]
pub enum HotReloadError {
    /// Filesystem I/O failure while reading or staging an artifact.
    #[error("hot-reload staging I/O failed for `{path}`: {source}")]
    Io {
        /// Path involved in the I/O operation.
        path: PathBuf,
        /// Underlying OS I/O error.
        #[source]
        source: std::io::Error,
    },
    /// Detecting or preparing the staged plugin artifact failed.
    #[error("hot-reload artifact routing failed: {0}")]
    Routing(#[from] ArtifactRoutingError),
    /// Requested logical plugin key is not currently mounted in the controller.
    #[error("plugin `{key}` is not mounted in HotReloadController")]
    NotMounted {
        /// Missing plugin key.
        key: String,
    },
    /// Requested logical plugin key is already mounted.
    #[error("plugin `{key}` is already mounted in HotReloadController")]
    AlreadyMounted {
        /// Duplicate plugin key.
        key: String,
    },
    /// Spawning the new plugin generation in `cordis-core` failed.
    #[error("failed to spawn generation {generation} of `{key}`: {detail}")]
    SpawnFailed {
        /// Logical plugin key.
        key: String,
        /// Generation number that failed to spawn.
        generation: u64,
        /// Diagnostic error detail.
        detail: String,
    },
    /// Draining/disposing the retired `FiberHandle` generation failed.
    #[error("failed to drain generation {generation} of `{key}`: {detail}")]
    DrainFailed {
        /// Logical plugin key.
        key: String,
        /// Retired generation number that failed to drain.
        generation: u64,
        /// Diagnostic error detail.
        detail: String,
    },
    /// The plugin generation has entered `Draining` and is rejecting new calls.
    #[error("plugin `{key}` generation {generation} is draining and rejecting new calls")]
    Draining {
        /// Logical plugin key.
        key: String,
        /// Draining generation number.
        generation: u64,
    },
    /// Parsing, selecting, or SHA-256 verifying a `cordis.bundle.json` failed.
    #[error("hot-reload bundle routing failed: {0}")]
    Bundle(#[from] BundleRoutingError),
    /// Host permission policy compilation or hot-reload privilege escalation gate failed.
    #[error("hot-reload permission gate failed: {0}")]
    Permission(#[from] PermissionHostError),
}

/// Safe unload policy configuration for [`HotReloadController`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HotReloadPolicy {
    /// Unload policy for native Rust `stabby` `cdylib` artifacts.
    ///
    /// Defaults to [`NativeUnloadPolicy::RetainMapping`] so OS `dlclose` /
    /// TLS destructor hazards never segfault across repeated reloads.
    pub stabby_unload_policy: NativeUnloadPolicy,
    /// Unload policy for minimal `extern "C"` native `.so` artifacts.
    ///
    /// Defaults to [`NativeUnloadPolicy::RetainMapping`] for maximum safety
    /// across arbitrary C/C++/Zig/Go shared libraries.
    pub c_abi_unload_policy: NativeUnloadPolicy,
    /// Maximum duration to wait for in-flight calls to drain after flipping
    /// the generation admission gate from `Active` to `Draining` before
    /// forcing `FiberHandle::dispose()` (default: 5 seconds).
    pub drain_timeout: Duration,
}

impl Default for HotReloadPolicy {
    fn default() -> Self {
        Self {
            stabby_unload_policy: NativeUnloadPolicy::RetainMapping,
            c_abi_unload_policy: NativeUnloadPolicy::RetainMapping,
            drain_timeout: Duration::from_secs(5),
        }
    }
}

/// Admission gate tracking `Active -> Draining` state and in-flight calls for
/// a single plugin generation.
#[derive(Debug)]
pub struct GenerationGate {
    generation: u64,
    draining: AtomicBool,
    in_flight: AtomicUsize,
    drained_notify: Notify,
}

impl GenerationGate {
    /// Creates a new `Active` gate for `generation`.
    pub fn new(generation: u64) -> Self {
        Self {
            generation,
            draining: AtomicBool::new(false),
            in_flight: AtomicUsize::new(0),
            drained_notify: Notify::new(),
        }
    }

    /// Returns `true` if this generation has transitioned to `Draining`.
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    /// Resets `draining` back to `false` if a reload is cancelled before disposal.
    pub(crate) fn reset_draining(&self) {
        self.draining.store(false, Ordering::SeqCst);
    }

    /// Returns the current number of active in-flight calls on this generation.
    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    /// Attempts to admit one in-flight call on this generation.
    ///
    /// Fails immediately with [`HotReloadError::Draining`] once draining starts.
    pub fn try_acquire(self: &Arc<Self>, key: &str) -> Result<InFlightGuard, HotReloadError> {
        if self.draining.load(Ordering::SeqCst) {
            return Err(HotReloadError::Draining {
                key: key.to_owned(),
                generation: self.generation,
            });
        }
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        // Re-check after increment to close the race window with drain().
        if self.draining.load(Ordering::SeqCst) {
            let prev = self.in_flight.fetch_sub(1, Ordering::SeqCst);
            if prev == 1 {
                self.drained_notify.notify_waiters();
            }
            return Err(HotReloadError::Draining {
                key: key.to_owned(),
                generation: self.generation,
            });
        }
        Ok(InFlightGuard {
            gate: Arc::clone(self),
        })
    }

    /// Transitions the gate from `Active` to `Draining` and waits up to
    /// `timeout` for all in-flight calls to complete.
    ///
    /// Returns `(forced_timeout, remaining_in_flight, elapsed)`.
    pub async fn drain(&self, timeout: Duration) -> (bool, usize, Duration) {
        let start = Instant::now();
        self.draining.store(true, Ordering::SeqCst);
        let wait_fut = async {
            loop {
                let notified = self.drained_notify.notified();
                tokio::pin!(notified);
                // Register waiter BEFORE checking `in_flight` so no wakeup is lost.
                notified.as_mut().enable();
                if self.in_flight.load(Ordering::SeqCst) == 0 {
                    return;
                }
                notified.await;
            }
        };
        match tokio::time::timeout(timeout, wait_fut).await {
            Ok(()) => (false, 0, start.elapsed()),
            Err(_) => (true, self.in_flight.load(Ordering::SeqCst), start.elapsed()),
        }
    }
}

/// RAII guard representing one active in-flight call on a plugin generation.
///
/// Automatically decrements the in-flight counter and wakes any waiting
/// hot-reload drain when dropped.
#[derive(Debug)]
pub struct InFlightGuard {
    gate: Arc<GenerationGate>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let prev = self.gate.in_flight.fetch_sub(1, Ordering::SeqCst);
        if prev == 1 && self.gate.draining.load(Ordering::SeqCst) {
            self.gate.drained_notify.notify_waiters();
        }
    }
}

/// Metadata describing one versioned, content-hashed staged artifact on disk.
#[derive(Clone, Debug)]
pub struct StagedArtifact {
    /// Logical plugin key.
    pub logical_key: String,
    /// Monotonic staging generation number (1-based).
    pub generation: u64,
    /// Full SHA-256 hex digest of the staged artifact bytes.
    pub sha256_hex: String,
    /// Original source artifact path on disk.
    pub source_path: PathBuf,
    /// Unique versioned staging path passed to `dlopen` / `Wasmtime`.
    pub staged_path: PathBuf,
    /// Shared rollback-safe lease owning `staged_path`.
    pub lease: Arc<StagedFileLease>,
}

/// Manages versioned, content-hashed staging copies of dynamic plugin binaries
/// so overwriting a `.so` or `.wasm` in-place on disk never triggers `SIGBUS`
/// in an already-mapped generation.
pub struct ArtifactStagingDir {
    root: PathBuf,
    next_generation: AtomicU64,
}

impl ArtifactStagingDir {
    /// Create or open a staging directory at `root`.
    ///
    /// On Unix, creates the directory with mode `0o700` and verifies via
    /// `symlink_metadata` that `root` is a real directory (not a symlink)
    /// owned by the current effective UID.
    pub fn new(root: impl AsRef<Path>) -> Result<Self, HotReloadError> {
        let root_path = root.as_ref().to_path_buf();
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder
            .create(&root_path)
            .map_err(|source| HotReloadError::Io {
                path: root_path.clone(),
                source,
            })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
            let dir_file = {
                let parent = root_path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                let leaf = root_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| HotReloadError::Io {
                        path: root_path.clone(),
                        source: std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "staging directory must have a valid directory name",
                        ),
                    })?;
                let rel =
                    cordis_bundle::SafeRelPath::parse(leaf).map_err(|err| HotReloadError::Io {
                        path: root_path.clone(),
                        source: std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            err.to_string(),
                        ),
                    })?;
                let (_, file) =
                    cordis_bundle::safe_fs::open_confined_dir(parent, &rel).map_err(|err| {
                        let source = match err {
                            cordis_bundle::SafeFsError::Io { source, .. } => source,
                            other => std::io::Error::new(
                                std::io::ErrorKind::PermissionDenied,
                                other.to_string(),
                            ),
                        };
                        HotReloadError::Io {
                            path: root_path.clone(),
                            source,
                        }
                    })?;
                file
            };
            let meta = dir_file.metadata().map_err(|source| HotReloadError::Io {
                path: root_path.clone(),
                source,
            })?;
            if !meta.is_dir() {
                return Err(HotReloadError::Io {
                    path: root_path,
                    source: std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "staging directory must be a real directory, not a symlink",
                    ),
                });
            }
            let euid = current_euid();
            if meta.uid() != euid {
                return Err(HotReloadError::Io {
                    path: root_path,
                    source: std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                            "staging directory is owned by uid {}, expected current euid {euid}",
                            meta.uid()
                        ),
                    ),
                });
            }
            dir_file
                .set_permissions(std::fs::Permissions::from_mode(0o700))
                .map_err(|source| HotReloadError::Io {
                    path: root_path.clone(),
                    source,
                })?;
        }
        #[cfg(not(unix))]
        {
            let meta =
                std::fs::symlink_metadata(&root_path).map_err(|source| HotReloadError::Io {
                    path: root_path.clone(),
                    source,
                })?;
            #[cfg(windows)]
            let is_reparse = {
                use std::os::windows::fs::MetadataExt as _;
                (meta.file_attributes() & 0x0400) != 0
            };
            #[cfg(not(windows))]
            let is_reparse = false;
            if meta.file_type().is_symlink() || is_reparse || !meta.is_dir() {
                return Err(HotReloadError::Io {
                    path: root_path,
                    source: std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "staging directory must be a real directory, not a symlink",
                    ),
                });
            }
        }
        Ok(Self {
            root: root_path,
            next_generation: AtomicU64::new(0),
        })
    }

    /// Return the root directory path used for staged binaries.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Snapshot `source_path`, compute its SHA-256 digest, and atomically
    /// publish a unique versioned copy inside the staging directory.
    ///
    /// Opens with `O_NOFOLLOW | O_NONBLOCK` on Unix, verifies a regular file,
    /// and enforces [`MAX_BUNDLE_ARTIFACT_BYTES`].
    pub fn stage_artifact(
        &self,
        logical_key: &str,
        source_path: &Path,
    ) -> Result<StagedArtifact, HotReloadError> {
        let bytes = read_regular_file_bounded_nofollow(source_path, MAX_BUNDLE_ARTIFACT_BYTES)
            .map_err(|source| HotReloadError::Io {
                path: source_path.to_path_buf(),
                source,
            })?;
        self.stage_bytes(logical_key, source_path, &bytes)
    }

    /// Stage already-verified artifact `bytes` under a unique versioned path,
    /// avoiding any TOCTOU re-read after SHA-256 verification.
    pub fn stage_bytes(
        &self,
        logical_key: &str,
        source_path: &Path,
        bytes: &[u8],
    ) -> Result<StagedArtifact, HotReloadError> {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let digest = hasher.finalize();
        let mut sha256_hex = String::with_capacity(64);
        for b in digest {
            let _ = write!(&mut sha256_hex, "{b:02x}");
        }
        let short_hash = &sha256_hex[..16];

        let generation = self.next_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let sanitized_key: String = logical_key
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let ext = source_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("bin");

        let mut tmp = tempfile::Builder::new()
            .prefix(&format!(".{sanitized_key}-"))
            .suffix(".tmp")
            .tempfile_in(&self.root)
            .map_err(|source| HotReloadError::Io {
                path: self.root.clone(),
                source,
            })?;
        use std::io::Write as _;
        tmp.write_all(bytes).map_err(|source| HotReloadError::Io {
            path: tmp.path().to_path_buf(),
            source,
        })?;

        let pid = std::process::id();
        let mut attempt: u32 = 0;
        let staged_path = loop {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let final_name = if attempt == 0 {
                format!("{sanitized_key}-p{pid}-g{generation}-{nonce:x}-{short_hash}.{ext}")
            } else {
                format!(
                    "{sanitized_key}-p{pid}-g{generation}-{nonce:x}-r{attempt}-{short_hash}.{ext}"
                )
            };
            let candidate = self.root.join(&final_name);
            match tmp.persist_noclobber(&candidate) {
                Ok(_) => break candidate,
                Err(persist_err)
                    if persist_err.error.kind() == std::io::ErrorKind::AlreadyExists
                        && attempt < 16 =>
                {
                    tmp = persist_err.file;
                    attempt += 1;
                }
                Err(persist_err) => {
                    return Err(HotReloadError::Io {
                        path: candidate,
                        source: persist_err.error,
                    });
                }
            }
        };

        let lease = StagedFileLease::new(staged_path.clone(), None);
        Ok(StagedArtifact {
            logical_key: logical_key.to_owned(),
            generation,
            sha256_hex,
            source_path: source_path.to_path_buf(),
            staged_path,
            lease,
        })
    }
}

/// Receipt returned after mounting or hot-reloading a dynamic plugin.
#[derive(Clone, Debug)]
pub struct ReloadReceipt {
    /// Logical plugin key.
    pub logical_key: String,
    /// Previous generation number (`None` on initial mount).
    pub previous_generation: Option<u64>,
    /// Newly activated generation number.
    pub new_generation: u64,
    /// Detected artifact lane (`StabbyCdylib`, `CAbiCdylib`, `WasmComponent`,
    /// `CoreWasmModule`, etc.).
    pub artifact_kind: ArtifactKind,
    /// Unique versioned path on disk from which the new generation was loaded.
    pub staged_path: PathBuf,
    /// Full SHA-256 hex digest of the loaded artifact bytes.
    pub sha256_hex: String,
    /// Active [`FiberHandle`] for the newly mounted generation.
    pub fiber_handle: FiberHandle,
    /// `true` if `drain_timeout` expired before all in-flight calls finished
    /// and forced disposal was triggered.
    pub forced_drain: bool,
    /// Elapsed time spent waiting for the retired generation to drain.
    pub drain_elapsed: Duration,
}

struct LiveReloadSlot {
    source_path: PathBuf,
    bundle_plugin_id: Option<String>,
    bundle_lock_baseline: Option<PermissionLockEntry>,
    selected_target_abi: Option<(String, String)>,
    wasm_extension: Option<WasmBundleExtension>,
    checker: Option<Arc<PermissionChecker>>,
    runtime_deps: Option<RuntimeDeps>,
    config: serde_json::Value,
    inject: Vec<InjectEntry>,
    generation: u64,
    staged_lease: Arc<StagedFileLease>,
    sha256_hex: String,
    artifact_kind: ArtifactKind,
    handle: FiberHandle,
    gate: Arc<GenerationGate>,
}

struct ResolvedBundleInput {
    artifact_path: PathBuf,
    selected_target_abi: Option<(String, String)>,
    wasm_extension: Option<WasmBundleExtension>,
    verified_bytes: Option<Vec<u8>>,
    bundle_plugin_id: Option<String>,
    bundle_lock_baseline: Option<PermissionLockEntry>,
    checker: Option<Arc<PermissionChecker>>,
    runtime_deps: Option<RuntimeDeps>,
}

/// Combined lifecycle + per-key operation guard acquired by `mount`, `reload`,
/// and `unmount`. Field drop order ensures `_op_permit` drops before
/// `_prune_guard` (so orphaned `key_locks` entries prune immediately) and both
/// drop before `_lifecycle_permit`.
struct KeyOperationGuard {
    _op_permit: tokio::sync::OwnedSemaphorePermit,
    _prune_guard: KeyLockPruneGuard,
    _lifecycle_permit: tokio::sync::OwnedSemaphorePermit,
}

/// Result returned from blocking staging/preparation tasks.
///
/// Rust drops struct fields strictly in declaration order (RFC 1857),
/// guaranteeing that `prepared`, `resolved`, `staged`, and the cancellation
/// `guard` (`MountCancelGuard` / `ReloadCancelGuard`) always drop before
/// `op_guard` releases the per-key semaphore and global lifecycle permit—both
/// when a `spawn_blocking` `JoinHandle` is dropped before completion and when
/// held across `.await` points such as `old_gate.drain(...).await`.
struct StagedBlockingOutcome<G> {
    prepared: PreparedPlugin,
    resolved: ResolvedBundleInput,
    staged: StagedArtifact,
    artifact_kind: ArtifactKind,
    guard: G,
    op_guard: KeyOperationGuard,
}

/// RAII guard that prunes orphaned `key_locks` entries on any exit or async cancellation when the
/// key is not mounted and no other waiter references its semaphore.
struct KeyLockPruneGuard {
    key_locks: Arc<SyncMutex<HashMap<String, Weak<Semaphore>>>>,
    key: String,
    sem: Option<Arc<Semaphore>>,
}

impl Drop for KeyLockPruneGuard {
    fn drop(&mut self) {
        let mut locks = self.key_locks.lock();
        drop(self.sem.take());
        if locks.get(&self.key).is_some_and(|w| w.upgrade().is_none()) {
            locks.remove(&self.key);
        }
    }
}

fn unregister_resolver_slot(
    resolver: &UnifiedArtifactResolver,
    key: &str,
    _effective_id: Option<&str>,
) {
    resolver.register_permission_checker(key, None);
    resolver.register_plugin_id(key, None);
    resolver.unregister_target_abi(key);
    resolver.register_wasm_extension(key, None);
    resolver.unregister_artifact_path(key);
}

/// RAII cancellation/error guard for `HotReloadController::mount`.
struct MountCancelGuard {
    resolver: Arc<UnifiedArtifactResolver>,
    key: String,
    effective_id: Option<String>,
    staged_lease: Option<Arc<StagedFileLease>>,
    resolver_registered: bool,
    active: bool,
}

impl Drop for MountCancelGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if self.resolver_registered {
            unregister_resolver_slot(&self.resolver, &self.key, self.effective_id.as_deref());
        }
        // Dropping `staged_lease` deletes the staged file automatically once
        // the final `Arc` drops (unless a `RetainMapping` library retained it).
        let _ = self.staged_lease.take();
    }
}

enum ReloadCancelPhase {
    BeforeDispose {
        old_gate: Arc<GenerationGate>,
        old_staged_lease: Arc<StagedFileLease>,
        old_plugin_id: Option<String>,
        old_target_abi: Option<(String, String)>,
        old_wasm_extension: Option<WasmBundleExtension>,
        old_checker: Option<Arc<PermissionChecker>>,
    },
    AfterDispose {
        _old_staged_lease: Arc<StagedFileLease>,
        effective_id: Option<String>,
    },
}

/// RAII cancellation/error guard for `HotReloadController::reload`.
struct ReloadCancelGuard {
    resolver: Arc<UnifiedArtifactResolver>,
    slots: Arc<RwLock<HashMap<String, LiveReloadSlot>>>,
    key: String,
    new_staged_lease: Option<Arc<StagedFileLease>>,
    resolver_touched: bool,
    phase: ReloadCancelPhase,
    active: bool,
}

impl Drop for ReloadCancelGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        // Drop the failed generation's staged lease first so its temporary
        // file is removed cleanly unless retained by a `RetainMapping` mapping.
        let _ = self.new_staged_lease.take();
        match &self.phase {
            ReloadCancelPhase::BeforeDispose {
                old_gate,
                old_staged_lease,
                old_plugin_id,
                old_target_abi,
                old_wasm_extension,
                old_checker,
            } => {
                old_gate.reset_draining();
                if self.resolver_touched {
                    self.resolver
                        .register_artifact_path(&self.key, old_staged_lease.path());
                    self.resolver
                        .register_plugin_id(&self.key, old_plugin_id.clone());
                    match old_target_abi {
                        Some(target_abi) => self
                            .resolver
                            .register_target_abi(&self.key, target_abi.clone()),
                        None => self.resolver.unregister_target_abi(&self.key),
                    }
                    self.resolver
                        .register_wasm_extension(&self.key, old_wasm_extension.clone());
                    self.resolver
                        .register_permission_checker(&self.key, old_checker.clone());
                }
            }
            ReloadCancelPhase::AfterDispose { effective_id, .. } => {
                self.slots.write().remove(&self.key);
                unregister_resolver_slot(&self.resolver, &self.key, effective_id.as_deref());
                // Dropping `old_staged_lease` with `self.phase` deletes or
                // retains the retired staged file according to its lease state.
            }
        }
    }
}

/// RAII guard decremented when a detached drain/dispose task completes.
struct PendingDisposalGuard {
    pending: Arc<AtomicUsize>,
    done_notify: Arc<Notify>,
}

impl Drop for PendingDisposalGuard {
    fn drop(&mut self) {
        if self.pending.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.done_notify.notify_waiters();
        }
    }
}

/// Coordinates safe live hot reloading of `.so` and `.wasm` plugins inside a
/// running `cordis-core` [`Context`].
pub struct HotReloadController {
    root: Context,
    resolver: Arc<UnifiedArtifactResolver>,
    staging: Arc<ArtifactStagingDir>,
    policy: HotReloadPolicy,
    metrics: Arc<ExecutorMetrics>,
    slots: Arc<RwLock<HashMap<String, LiveReloadSlot>>>,
    key_locks: Arc<SyncMutex<HashMap<String, Weak<Semaphore>>>>,
    lifecycle_lock: Arc<Semaphore>,
    shutting_down: AtomicBool,
    pending_disposals: Arc<AtomicUsize>,
    disposals_done: Arc<Notify>,
    bundle_policy: BundleSelectionPolicy,
    permission_store: Option<Arc<RwLock<HostPermissionStore>>>,
    container_root: Option<PathBuf>,
}

impl HotReloadController {
    /// Create a new [`HotReloadController`] bound to `root`, using
    /// `staging_dir` for versioned artifact copies and enforcing `policy`.
    pub fn new(
        root: Context,
        staging_dir: impl AsRef<Path>,
        policy: HotReloadPolicy,
    ) -> Result<Self, HotReloadError> {
        let staging = Arc::new(ArtifactStagingDir::new(staging_dir)?);
        let resolver = UnifiedArtifactResolver::new()?
            .with_stabby_unload_policy(policy.stabby_unload_policy)
            .with_c_abi_unload_policy(policy.c_abi_unload_policy);
        Ok(Self {
            root,
            resolver: Arc::new(resolver),
            staging,
            policy,
            metrics: Arc::new(ExecutorMetrics::new()),
            slots: Arc::new(RwLock::new(HashMap::new())),
            key_locks: Arc::new(SyncMutex::new(HashMap::new())),
            lifecycle_lock: Arc::new(Semaphore::new(LIFECYCLE_READ_PERMITS as usize)),
            shutting_down: AtomicBool::new(false),
            pending_disposals: Arc::new(AtomicUsize::new(0)),
            disposals_done: Arc::new(Notify::new()),
            bundle_policy: BundleSelectionPolicy::PreferWasm,
            permission_store: None,
            container_root: None,
        })
    }

    fn key_lock(&self, key: &str) -> Arc<Semaphore> {
        let mut locks = self.key_locks.lock();
        if let Some(existing) = locks.get(key).and_then(Weak::upgrade) {
            return existing;
        }
        let sem = Arc::new(Semaphore::new(1));
        locks.insert(key.to_owned(), Arc::downgrade(&sem));
        sem
    }

    async fn acquire_key_operation_guard(
        &self,
        key: &str,
    ) -> Result<KeyOperationGuard, HotReloadError> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(HotReloadError::Draining {
                key: key.to_owned(),
                generation: 0,
            });
        }
        let lifecycle_permit = Arc::clone(&self.lifecycle_lock)
            .acquire_owned()
            .await
            .map_err(|_| HotReloadError::Draining {
                key: key.to_owned(),
                generation: 0,
            })?;
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(HotReloadError::Draining {
                key: key.to_owned(),
                generation: 0,
            });
        }
        let sem = self.key_lock(key);
        let prune_guard = KeyLockPruneGuard {
            key_locks: Arc::clone(&self.key_locks),
            key: key.to_owned(),
            sem: Some(Arc::clone(&sem)),
        };
        let op_permit = sem
            .acquire_owned()
            .await
            .expect("per-key semaphore is never closed");
        Ok(KeyOperationGuard {
            _op_permit: op_permit,
            _prune_guard: prune_guard,
            _lifecycle_permit: lifecycle_permit,
        })
    }

    /// Configures the multi-target selection policy used when mounting or
    /// reloading `cordis.bundle.json` bundles.
    pub fn with_bundle_policy(mut self, policy: BundleSelectionPolicy) -> Self {
        self.bundle_policy = policy;
        self.resolver.set_bundle_policy(policy);
        self
    }

    /// Attaches a host [`HostPermissionStore`] and per-plugin container root so
    /// `mount` validates initial entitlements and `reload` automatically blocks
    /// unapproved privilege escalations before draining the active generation.
    pub fn with_permission_store(
        mut self,
        store: Arc<RwLock<HostPermissionStore>>,
        container_root: impl Into<PathBuf>,
    ) -> Self {
        let container_root = container_root.into();
        self.resolver
            .set_permission_store(Arc::clone(&store), container_root.clone());
        self.permission_store = Some(store);
        self.container_root = Some(container_root);
        self
    }

    /// Returns the shared [`ExecutorMetrics`] tracking hot reloads and drain
    /// timeouts.
    pub fn metrics(&self) -> &Arc<ExecutorMetrics> {
        &self.metrics
    }

    /// Acquires an RAII [`InFlightGuard`] for the currently active generation
    /// of `key`. Fails immediately with [`HotReloadError::Draining`] once a
    /// hot-reload drain has begun.
    pub fn try_acquire_in_flight(&self, key: &str) -> Result<InFlightGuard, HotReloadError> {
        let gate = {
            let slots = self.slots.read();
            let slot = slots.get(key).ok_or_else(|| HotReloadError::NotMounted {
                key: key.to_owned(),
            })?;
            Arc::clone(&slot.gate)
        };
        gate.try_acquire(key)
    }

    /// Return the underlying [`UnifiedArtifactResolver`] (for inspecting live
    /// store/instance leak counters or registering companion handlers).
    pub fn resolver(&self) -> &Arc<UnifiedArtifactResolver> {
        &self.resolver
    }

    /// Return the staging directory manager.
    pub fn staging(&self) -> &ArtifactStagingDir {
        &self.staging
    }

    /// Mount an initial dynamic plugin generation from `source_path`.
    pub async fn mount(
        &self,
        key: impl Into<String>,
        source_path: impl AsRef<Path>,
        config: serde_json::Value,
        inject: Vec<InjectEntry>,
    ) -> Result<ReloadReceipt, HotReloadError> {
        let key = key.into();
        let op_guard = self.acquire_key_operation_guard(&key).await?;

        if self.slots.read().contains_key(&key) {
            return Err(HotReloadError::AlreadyMounted { key });
        }

        let mount_guard = MountCancelGuard {
            resolver: Arc::clone(&self.resolver),
            key: key.clone(),
            effective_id: None,
            staged_lease: None,
            resolver_registered: false,
            active: true,
        };

        let original_source_path = source_path.as_ref().to_path_buf();
        let staging = Arc::clone(&self.staging);
        let resolver = Arc::clone(&self.resolver);
        let bundle_policy = self.bundle_policy;
        let permission_store = self.permission_store.clone();
        let container_root = self.container_root.clone();
        let policy = self.policy;
        let key_for_blocking = key.clone();
        let source_for_blocking = original_source_path.clone();
        let config_for_blocking = config.clone();
        let inject_for_blocking = inject.clone();

        // Offload bundle reads, SHA-256 hashing, staging copy, and native
        // `dlopen` (`Library::new`) onto Tokio's blocking pool.
        let staged_mount = tokio::task::spawn_blocking(move || {
            // Keep `op_guard` declared before `mount_guard` (and last in `StagedBlockingOutcome`)
            // so error/panic unwinds and cancelled-future drops always run `MountCancelGuard::drop`
            // and drop staged/prepared state before releasing permits.
            let op_guard = op_guard;
            let mut mount_guard = mount_guard;
            let (staged, artifact_kind, resolved, prepared) = stage_and_validate_artifact_blocking(
                &staging,
                &resolver,
                &key_for_blocking,
                &source_for_blocking,
                false,
                None,
                None,
                None,
                None,
                bundle_policy,
                permission_store.as_ref(),
                container_root.as_deref(),
                policy,
                &config_for_blocking,
                &inject_for_blocking,
                |lease| mount_guard.staged_lease = Some(lease),
                || mount_guard.resolver_registered = true,
            )?;
            mount_guard.effective_id = resolved.bundle_plugin_id.clone();
            Ok::<_, HotReloadError>(StagedBlockingOutcome {
                prepared,
                resolved,
                staged,
                artifact_kind,
                guard: mount_guard,
                op_guard,
            })
        })
        .await
        .map_err(|join_err| HotReloadError::SpawnFailed {
            key: key.clone(),
            generation: 0,
            detail: format!("blocking mount staging task failed: {join_err}"),
        })??;

        let staged_generation = staged_mount.staged.generation;
        let root = self.root.clone();
        let slots = Arc::clone(&self.slots);
        let pending = Arc::clone(&self.pending_disposals);
        let done_notify = Arc::clone(&self.disposals_done);
        let key_for_err = key.clone();
        pending.fetch_add(1, Ordering::SeqCst);
        let pending_guard = PendingDisposalGuard {
            pending,
            done_notify,
        };

        // Run `root.spawn(prepared)` + slot commit in a detached task holding the owned permits
        // and `PendingDisposalGuard` so cancelling `mount()` mid-spawn never orphans a live fiber
        // or deletes an in-use staged artifact.
        let spawn_task = tokio::spawn(async move {
            let _pending_guard = pending_guard;
            let _op_guard = staged_mount.op_guard;
            let mut mount_guard = staged_mount.guard;
            let staged = staged_mount.staged;
            let resolved = staged_mount.resolved;
            let artifact_kind = staged_mount.artifact_kind;
            let prepared = staged_mount.prepared;

            let handle = root
                .spawn(prepared)
                .await
                .map_err(|err| HotReloadError::SpawnFailed {
                    key: key.clone(),
                    generation: staged.generation,
                    detail: err.to_string(),
                })?;

            let receipt = ReloadReceipt {
                logical_key: key.clone(),
                previous_generation: None,
                new_generation: staged.generation,
                artifact_kind,
                staged_path: staged.staged_path.clone(),
                sha256_hex: staged.sha256_hex.clone(),
                fiber_handle: handle.clone(),
                forced_drain: false,
                drain_elapsed: Duration::ZERO,
            };

            slots.write().insert(
                key,
                LiveReloadSlot {
                    source_path: original_source_path,
                    bundle_plugin_id: resolved.bundle_plugin_id,
                    bundle_lock_baseline: resolved.bundle_lock_baseline,
                    selected_target_abi: resolved.selected_target_abi,
                    wasm_extension: resolved.wasm_extension,
                    checker: resolved.checker,
                    runtime_deps: resolved.runtime_deps,
                    config,
                    inject,
                    generation: staged.generation,
                    staged_lease: staged.lease,
                    sha256_hex: staged.sha256_hex,
                    artifact_kind,
                    handle,
                    gate: Arc::new(GenerationGate::new(staged.generation)),
                },
            );
            mount_guard.active = false;

            Ok(receipt)
        });

        spawn_task
            .await
            .map_err(|join_err| HotReloadError::SpawnFailed {
                key: key_for_err,
                generation: staged_generation,
                detail: join_err.to_string(),
            })?
    }

    /// Reload an already-mounted dynamic plugin from its `source_path` on disk.
    ///
    /// Stages and validates the updated artifact BEFORE draining the previous
    /// generation. If staging, bundle SHA-256 verification, permission upgrade
    /// gating, or preparation fails, the currently active generation remains
    /// running undisturbed and the failed staged copy is removed cleanly via
    /// [`StagedFileLease`]. If spawning the new generation fails after draining
    /// the previous generation, rolls back to the retained previous staged
    /// artifact whose [`Arc<StagedFileLease>`] is kept alive across spawn.
    pub async fn reload(
        &self,
        key: &str,
        new_config: Option<serde_json::Value>,
    ) -> Result<ReloadReceipt, HotReloadError> {
        let op_guard = self.acquire_key_operation_guard(key).await?;

        let (
            source_path,
            expected_plugin_id,
            old_lock_baseline,
            old_target_abi,
            old_wasm_extension,
            old_staged_lease,
            old_sha256_hex,
            old_artifact_kind,
            old_checker,
            old_runtime_deps,
            old_config,
            config,
            inject,
            prev_gen,
            old_handle,
            old_gate,
        ) = {
            let slots = self.slots.read();
            let slot = slots.get(key).ok_or_else(|| HotReloadError::NotMounted {
                key: key.to_owned(),
            })?;
            let old_config = slot.config.clone();
            let next_config = new_config.unwrap_or_else(|| old_config.clone());
            (
                slot.source_path.clone(),
                slot.bundle_plugin_id.clone(),
                slot.bundle_lock_baseline.clone(),
                slot.selected_target_abi.clone(),
                slot.wasm_extension.clone(),
                Arc::clone(&slot.staged_lease),
                slot.sha256_hex.clone(),
                slot.artifact_kind,
                slot.checker.clone(),
                slot.runtime_deps.clone(),
                old_config,
                next_config,
                slot.inject.clone(),
                slot.generation,
                slot.handle.clone(),
                Arc::clone(&slot.gate),
            )
        };

        let reload_guard = ReloadCancelGuard {
            resolver: Arc::clone(&self.resolver),
            slots: Arc::clone(&self.slots),
            key: key.to_owned(),
            new_staged_lease: None,
            resolver_touched: false,
            phase: ReloadCancelPhase::BeforeDispose {
                old_gate: Arc::clone(&old_gate),
                old_staged_lease: Arc::clone(&old_staged_lease),
                old_plugin_id: expected_plugin_id.clone(),
                old_target_abi: old_target_abi.clone(),
                old_wasm_extension: old_wasm_extension.clone(),
                old_checker: old_checker.clone(),
            },
            active: true,
        };

        // 0-2. Offload bundle verification, file reads, SHA-256 hashing,
        //      staging copy, and `dlopen` (`prepare_staged_with_resolver`)
        //      onto Tokio's blocking pool BEFORE draining the active generation.
        let staging = Arc::clone(&self.staging);
        let resolver_for_blocking = Arc::clone(&self.resolver);
        let bundle_policy = self.bundle_policy;
        let permission_store = self.permission_store.clone();
        let permission_store_for_rb = self.permission_store.clone();
        let container_root = self.container_root.clone();
        let policy = self.policy;
        let key_for_blocking = key.to_owned();
        let source_for_blocking = source_path.clone();
        let expected_id_for_blocking = expected_plugin_id.clone();
        let old_baseline_for_blocking = old_lock_baseline.clone();
        let old_checker_for_blocking = old_checker.clone();
        let config_for_blocking = config.clone();
        let inject_for_blocking = inject.clone();

        let staged_reload = tokio::task::spawn_blocking(move || {
            // Keep `op_guard` declared before `reload_guard` (and last in `StagedBlockingOutcome`)
            // so error/panic unwinds and cancelled-future drops always run
            // `ReloadCancelGuard::drop` and drop staged/prepared state before releasing permits.
            let op_guard = op_guard;
            let mut reload_guard = reload_guard;
            let (staged, artifact_kind, resolved, prepared) = stage_and_validate_artifact_blocking(
                &staging,
                &resolver_for_blocking,
                &key_for_blocking,
                &source_for_blocking,
                true,
                expected_id_for_blocking.as_deref(),
                old_baseline_for_blocking.as_ref(),
                old_checker_for_blocking
                    .as_deref()
                    .map(PermissionChecker::grant),
                Some(old_artifact_kind),
                bundle_policy,
                permission_store.as_ref(),
                container_root.as_deref(),
                policy,
                &config_for_blocking,
                &inject_for_blocking,
                |lease| reload_guard.new_staged_lease = Some(lease),
                || reload_guard.resolver_touched = true,
            )?;
            Ok::<_, HotReloadError>(StagedBlockingOutcome {
                prepared,
                resolved,
                staged,
                artifact_kind,
                guard: reload_guard,
                op_guard,
            })
        })
        .await
        .map_err(|join_err| HotReloadError::SpawnFailed {
            key: key.to_owned(),
            generation: prev_gen,
            detail: format!("blocking reload staging task failed: {join_err}"),
        })??;

        // 3. Flip Active -> Draining admission gate and wait up to `drain_timeout`
        //    for in-flight calls to complete before forcing Fiber disposal.
        //    `staged_reload` stays intact across this `.await` so cancelling `reload()`
        //    drops `prepared`/`staged`/`ReloadCancelGuard` BEFORE `op_guard` releases permits.
        let (forced_drain, _remaining, drain_elapsed) =
            old_gate.drain(self.policy.drain_timeout).await;
        if forced_drain {
            self.metrics.record_drain_timeout();
        }

        // Transition guard phase before disposing `old_handle` and move the entire post-drain
        // critical section (`old_handle.dispose`, `root.spawn(prepared)`, and rollback
        // `root.spawn(old_prepared)`) into a detached Tokio task holding the owned permits,
        // `old_staged_lease`, and `PendingDisposalGuard`, so cancelling `reload()` mid-dispose/spawn
        // never orphans a live/partially-disposed fiber or deletes an in-use staged artifact.
        let effective_id_for_after_dispose = staged_reload
            .resolved
            .bundle_plugin_id
            .clone()
            .or_else(|| expected_plugin_id.clone());
        let old_staged_lease_for_after_dispose = Arc::clone(&old_staged_lease);

        let key_owned = key.to_owned();
        let new_generation = staged_reload.staged.generation;
        let root = self.root.clone();
        let resolver = Arc::clone(&self.resolver);
        let slots = Arc::clone(&self.slots);
        let metrics = Arc::clone(&self.metrics);
        let pending = Arc::clone(&self.pending_disposals);
        let done_notify = Arc::clone(&self.disposals_done);
        pending.fetch_add(1, Ordering::SeqCst);
        let pending_guard = PendingDisposalGuard {
            pending,
            done_notify,
        };

        let post_drain_task = tokio::spawn(async move {
            let _pending_guard = pending_guard;
            let _op_guard = staged_reload.op_guard;
            let mut reload_guard = staged_reload.guard;
            let staged = staged_reload.staged;
            let resolved = staged_reload.resolved;
            let artifact_kind = staged_reload.artifact_kind;
            let prepared = staged_reload.prepared;

            if let Err(err) = old_handle.dispose().await {
                return Err(HotReloadError::DrainFailed {
                    key: key_owned,
                    generation: prev_gen,
                    detail: err.to_string(),
                });
            }

            // Only transition to `AfterDispose` once `old_handle.dispose().await` has
            // actually succeeded; if disposal failed, `ReloadCancelGuard::drop` restores
            // the pre-reload slot & resolver metadata instead of deleting them.
            reload_guard.phase = ReloadCancelPhase::AfterDispose {
                _old_staged_lease: old_staged_lease_for_after_dispose,
                effective_id: effective_id_for_after_dispose,
            };

            // 4. Spawn the new generation while keeping `old_staged_lease`,
            //    `old_checker`, and `old_config` alive for rollback if spawn fails.
            let new_handle = match root.spawn(prepared).await {
                Ok(h) => h,
                Err(spawn_err) => {
                    // Release our leases on the failed new staged artifact so it is
                    // removed cleanly (unless retained by a `RetainMapping` mapping).
                    let _ = reload_guard.new_staged_lease.take();
                    let new_gen = staged.generation;
                    drop(staged);

                    // Attempt rollback by re-preparing and re-spawning the retained
                    // previous generation whose `old_staged_lease` kept the file on disk.
                    let resolver_rb = Arc::clone(&resolver);
                    let key_rb = key_owned.clone();
                    let expected_id_rb = expected_plugin_id.clone();
                    let old_lease_rb = Arc::clone(&old_staged_lease);
                    let old_config_rb = old_config.clone();
                    let inject_rb = inject.clone();
                    let old_target_abi_rb = old_target_abi.clone();
                    let old_wasm_extension_rb = old_wasm_extension.clone();
                    let old_checker_rb = old_checker.clone();
                    let old_runtime_deps_rb = old_runtime_deps.clone();
                    let old_prepared = tokio::task::spawn_blocking(move || {
                        prepare_staged_with_resolver(
                            &resolver_rb,
                            &key_rb,
                            expected_id_rb.as_deref(),
                            old_target_abi_rb.as_ref(),
                            old_wasm_extension_rb.as_ref(),
                            &old_lease_rb,
                            old_artifact_kind,
                            policy,
                            &old_config_rb,
                            &inject_rb,
                            old_checker_rb,
                            permission_store_for_rb.as_ref(),
                            old_runtime_deps_rb.as_ref(),
                        )
                    })
                    .await
                    .ok()
                    .and_then(Result::ok);

                    let rolled_back = match old_prepared {
                        Some(old_prepared) => root.spawn(old_prepared).await.ok(),
                        None => None,
                    };

                    if let Some(restored_handle) = rolled_back {
                        slots.write().insert(
                            key_owned.clone(),
                            LiveReloadSlot {
                                source_path,
                                bundle_plugin_id: expected_plugin_id,
                                bundle_lock_baseline: old_lock_baseline,
                                selected_target_abi: old_target_abi,
                                wasm_extension: old_wasm_extension,
                                checker: old_checker,
                                runtime_deps: old_runtime_deps,
                                config: old_config,
                                inject,
                                generation: prev_gen,
                                staged_lease: old_staged_lease,
                                sha256_hex: old_sha256_hex,
                                artifact_kind: old_artifact_kind,
                                handle: restored_handle,
                                gate: Arc::new(GenerationGate::new(prev_gen)),
                            },
                        );
                        reload_guard.active = false;
                    }
                    // If rollback failed, dropping `reload_guard` removes the dead slot,
                    // clears the resolver entries, and drops `old_staged_lease`.
                    return Err(HotReloadError::SpawnFailed {
                        key: key_owned,
                        generation: new_gen,
                        detail: spawn_err.to_string(),
                    });
                }
            };

            // New generation is live; commit the new slot and release the old lease.
            // If `old_handle` already completed `dlclose` under `UnloadOnDrop`
            // (`ABI_FLAG_SAFE_UNLOAD`), dropping `old_staged_lease` deletes the
            // retired file immediately; under `RetainMapping`, `old_staged_lease`
            // was marked retained so the still-mapped backing file stays intact.
            metrics.record_hot_reload();

            let receipt = ReloadReceipt {
                logical_key: key_owned.clone(),
                previous_generation: Some(prev_gen),
                new_generation: staged.generation,
                artifact_kind,
                staged_path: staged.staged_path.clone(),
                sha256_hex: staged.sha256_hex.clone(),
                fiber_handle: new_handle.clone(),
                forced_drain,
                drain_elapsed,
            };

            slots.write().insert(
                key_owned,
                LiveReloadSlot {
                    source_path,
                    bundle_plugin_id: resolved.bundle_plugin_id,
                    bundle_lock_baseline: resolved.bundle_lock_baseline,
                    selected_target_abi: resolved.selected_target_abi,
                    wasm_extension: resolved.wasm_extension,
                    checker: resolved.checker,
                    runtime_deps: resolved.runtime_deps,
                    config,
                    inject,
                    generation: staged.generation,
                    staged_lease: staged.lease,
                    sha256_hex: staged.sha256_hex,
                    artifact_kind,
                    handle: new_handle,
                    gate: Arc::new(GenerationGate::new(staged.generation)),
                },
            );
            reload_guard.active = false;
            drop(reload_guard);
            drop(old_staged_lease);

            Ok(receipt)
        });

        post_drain_task
            .await
            .map_err(|join_err| HotReloadError::SpawnFailed {
                key: key.to_owned(),
                generation: new_generation,
                detail: join_err.to_string(),
            })?
    }

    /// Return the currently active generation number and staged path for `key`.
    pub fn current_generation(&self, key: &str) -> Option<(u64, PathBuf, String, ArtifactKind)> {
        let slots = self.slots.read();
        slots.get(key).map(|s| {
            (
                s.generation,
                s.staged_lease.path().to_path_buf(),
                s.sha256_hex.clone(),
                s.artifact_kind,
            )
        })
    }

    /// Unmount and fully drain one managed plugin.
    pub async fn unmount(&self, key: &str) -> Result<(), HotReloadError> {
        let op_guard = self.acquire_key_operation_guard(key).await?;

        let Some(slot) = self.slots.write().remove(key) else {
            return Err(HotReloadError::NotMounted {
                key: key.to_owned(),
            });
        };
        unregister_resolver_slot(&self.resolver, key, slot.bundle_plugin_id.as_deref());

        let slot_generation = slot.generation;
        let key_owned = key.to_owned();
        let metrics = Arc::clone(&self.metrics);
        let policy = self.policy;
        let pending = Arc::clone(&self.pending_disposals);
        let done_notify = Arc::clone(&self.disposals_done);
        pending.fetch_add(1, Ordering::SeqCst);
        let pending_guard = PendingDisposalGuard {
            pending,
            done_notify,
        };

        // Run drain + dispose + staged-lease drop in a detached Tokio task so dropping the
        // `unmount` future mid-await never orphans the removed slot or leaks its fiber/files.
        // Bind `_prune_guard` before `_op_permit` so `_op_permit` drops first and `_prune_guard`
        // prunes the `key_locks` entry immediately afterward even when `unmount()` is cancelled.
        let handle = tokio::spawn(async move {
            let _pending_guard = pending_guard;
            let _op_guard = op_guard;
            let (forced, _, _) = slot.gate.drain(policy.drain_timeout).await;
            if forced {
                metrics.record_drain_timeout();
            }
            let dispose_res =
                slot.handle
                    .dispose()
                    .await
                    .map_err(|err| HotReloadError::DrainFailed {
                        key: key_owned,
                        generation: slot.generation,
                        detail: err.to_string(),
                    });
            // Dropping `slot.staged_lease` removes the staged file once the
            // retired library unloads (or retains it under `RetainMapping`).
            drop(slot.staged_lease);
            dispose_res
        });

        handle
            .await
            .map_err(|join_err| HotReloadError::DrainFailed {
                key: key.to_owned(),
                generation: slot_generation,
                detail: join_err.to_string(),
            })?
    }

    /// Drain and unmount all managed plugins cleanly and concurrently so total
    /// drain time is bounded by a single `drain_timeout`.
    ///
    /// Monotonically sets `shutting_down` (never resetting it on cancellation) and runs each
    /// drained slot's drain/dispose/cleanup in a detached task so cancelling mid-await never
    /// aborts or leaks already-drained slots, and concurrent `shutdown_all` calls wait for all
    /// in-flight disposals to complete.
    pub async fn shutdown_all(&self) -> Result<(), HotReloadError> {
        self.shutting_down.store(true, Ordering::Release);
        let _lifecycle = self
            .lifecycle_lock
            .acquire_many(LIFECYCLE_READ_PERMITS)
            .await;
        let drained: Vec<(String, LiveReloadSlot)> = self.slots.write().drain().collect();
        self.key_locks.lock().clear();

        let mut handles = Vec::with_capacity(drained.len());
        for (key, slot) in drained {
            let resolver = Arc::clone(&self.resolver);
            let metrics = Arc::clone(&self.metrics);
            let policy = self.policy;
            let pending = Arc::clone(&self.pending_disposals);
            let done_notify = Arc::clone(&self.disposals_done);
            pending.fetch_add(1, Ordering::SeqCst);
            let pending_guard = PendingDisposalGuard {
                pending,
                done_notify,
            };
            handles.push(tokio::spawn(async move {
                let _pending_guard = pending_guard;
                unregister_resolver_slot(&resolver, &key, slot.bundle_plugin_id.as_deref());
                let (forced, _, _) = slot.gate.drain(policy.drain_timeout).await;
                if forced {
                    metrics.record_drain_timeout();
                }
                let res = slot
                    .handle
                    .dispose()
                    .await
                    .map_err(|err| HotReloadError::DrainFailed {
                        key,
                        generation: slot.generation,
                        detail: err.to_string(),
                    });
                drop(slot.staged_lease);
                res
            }));
        }
        drop(_lifecycle);

        let mut first_err: Option<HotReloadError> = None;
        for handle in handles {
            match handle.await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
                Err(join_err) => {
                    if first_err.is_none() {
                        first_err = Some(HotReloadError::DrainFailed {
                            key: "<shutdown-task>".to_owned(),
                            generation: 0,
                            detail: join_err.to_string(),
                        });
                    }
                }
            }
        }

        loop {
            let notified = self.disposals_done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.pending_disposals.load(Ordering::SeqCst) == 0 {
                break;
            }
            notified.await;
        }

        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stage_and_validate_artifact_blocking(
    staging: &ArtifactStagingDir,
    resolver: &UnifiedArtifactResolver,
    key: &str,
    source_path: &Path,
    is_upgrade: bool,
    expected_plugin_id: Option<&str>,
    previous_baseline: Option<&PermissionLockEntry>,
    previous_grant: Option<&PermissionGrant>,
    old_artifact_kind: Option<ArtifactKind>,
    bundle_policy: BundleSelectionPolicy,
    permission_store: Option<&Arc<RwLock<HostPermissionStore>>>,
    container_root: Option<&Path>,
    policy: HotReloadPolicy,
    config: &serde_json::Value,
    inject: &[InjectEntry],
    on_staged: impl FnOnce(Arc<StagedFileLease>),
    on_resolver_touch: impl FnOnce(),
) -> Result<
    (
        StagedArtifact,
        ArtifactKind,
        ResolvedBundleInput,
        PreparedPlugin,
    ),
    HotReloadError,
> {
    let resolved = resolve_bundle_if_applicable_blocking(
        source_path,
        is_upgrade,
        expected_plugin_id,
        previous_baseline,
        previous_grant,
        bundle_policy,
        permission_store,
        container_root,
        staging.root(),
    )?;

    let staged = match resolved.verified_bytes.as_deref() {
        Some(bytes) => staging.stage_bytes(key, &resolved.artifact_path, bytes)?,
        None => staging.stage_artifact(key, &resolved.artifact_path)?,
    };
    on_staged(Arc::clone(&staged.lease));

    let artifact_kind = match resolved.verified_bytes.as_deref() {
        Some(bytes) => detect_artifact_kind_from_bytes(&staged.staged_path, bytes)?,
        None => detect_artifact_kind(&staged.staged_path)?,
    };
    if let Some((ref target, ref abi)) = resolved.selected_target_abi {
        validate_bundle_target_matches_kind(target, abi, artifact_kind, &staged.staged_path)?;
    }
    let effective_plugin_id = resolved.bundle_plugin_id.as_deref().unwrap_or(key);
    if let Some(old_kind) = old_artifact_kind
        && !matches!(
            old_kind,
            ArtifactKind::StabbyCdylib | ArtifactKind::CAbiCdylib
        )
        && matches!(
            artifact_kind,
            ArtifactKind::StabbyCdylib | ArtifactKind::CAbiCdylib
        )
    {
        return Err(HotReloadError::Permission(PermissionHostError::Compile(
            cordis_permissions::PermissionError::Denied {
                plugin_id: effective_plugin_id.to_owned(),
                permission: "sys:native-load".to_owned(),
                resource: staged.staged_path.display().to_string(),
                reason: "hot-reload cannot transition a non-native plugin to an unsandboxed native shared library without unmount and explicit re-approval".to_owned(),
            },
        )));
    }

    on_resolver_touch();
    let prepared = prepare_staged_with_resolver(
        resolver,
        key,
        resolved.bundle_plugin_id.as_deref(),
        resolved.selected_target_abi.as_ref(),
        resolved.wasm_extension.as_ref(),
        &staged.lease,
        artifact_kind,
        policy,
        config,
        inject,
        resolved.checker.clone(),
        permission_store,
        resolved.runtime_deps.as_ref(),
    )?;
    Ok((staged, artifact_kind, resolved, prepared))
}

#[allow(clippy::too_many_arguments)]
fn resolve_bundle_if_applicable_blocking(
    source_path: &Path,
    is_upgrade: bool,
    expected_plugin_id: Option<&str>,
    previous_baseline: Option<&PermissionLockEntry>,
    previous_grant: Option<&PermissionGrant>,
    bundle_policy: BundleSelectionPolicy,
    permission_store: Option<&Arc<RwLock<HostPermissionStore>>>,
    container_root: Option<&Path>,
    staging_root: &Path,
) -> Result<ResolvedBundleInput, HotReloadError> {
    let Some(bundle_path) = locate_bundle_file(source_path) else {
        if let Some(expected) = expected_plugin_id {
            return Err(HotReloadError::Bundle(BundleRoutingError::Invalid(
                format!(
                    "hot-reload cannot downgrade bundle plugin '{expected}' to non-bundle artifact '{}'",
                    source_path.display()
                ),
            )));
        }
        return Ok(ResolvedBundleInput {
            artifact_path: source_path.to_path_buf(),
            selected_target_abi: None,
            wasm_extension: None,
            verified_bytes: None,
            bundle_plugin_id: None,
            bundle_lock_baseline: None,
            checker: None,
            runtime_deps: None,
        });
    };
    if is_upgrade && expected_plugin_id.is_none() {
        return Err(HotReloadError::Bundle(BundleRoutingError::Invalid(
            format!(
                "hot-reload cannot transition raw non-bundle plugin '{}' into bundle manifest '{}'",
                source_path.display(),
                bundle_path.display()
            ),
        )));
    }
    let manifest = HostBundleManifest::from_file(&bundle_path)?;
    if let Some(expected) = expected_plugin_id
        && manifest.plugin_id != expected
    {
        return Err(HotReloadError::Bundle(BundleRoutingError::Invalid(
            format!(
                "hot-reload bundle plugin_id changed from '{expected}' to '{}'",
                manifest.plugin_id
            ),
        )));
    }
    let bundle_root = bundle_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let selected = manifest.select_artifact(bundle_root, bundle_policy)?;

    let lock_baseline = lock_entry_from_entitlements(
        &manifest.plugin_id,
        selected.artifact.artifact_digest.to_string(),
        &manifest.permissions,
    )
    .map_err(PermissionHostError::Compile)?;

    let mut compiled_checker = None;
    if let Some(store_lock) = permission_store {
        let base = container_root
            .map(Path::to_path_buf)
            .unwrap_or_else(|| staging_root.join("containers"));
        let checker = if is_upgrade {
            let dirs = prepare_container_dirs(&base, &manifest.plugin_id)
                .map_err(|(path, source)| HotReloadError::Io { path, source })?;
            let store = store_lock.read();
            Arc::new(store.evaluate_hot_reload_upgrade_with_grant(
                &manifest.plugin_id,
                selected.artifact.artifact_digest.to_string(),
                &manifest.permissions,
                Some(dirs),
                previous_baseline,
                previous_grant,
            )?)
        } else {
            prepare_container_and_checker(
                store_lock,
                &base,
                &manifest.plugin_id,
                &manifest.permissions,
            )
            .map_err(|err| match err {
                ArtifactRoutingError::Permission(perm) => HotReloadError::Permission(perm),
                ArtifactRoutingError::Io { path, source } => HotReloadError::Io { path, source },
                other => HotReloadError::Routing(other),
            })?
        };
        compiled_checker = Some(checker);
    }

    Ok(ResolvedBundleInput {
        artifact_path: selected.resolved_path,
        selected_target_abi: Some((selected.artifact.target, selected.artifact.abi)),
        wasm_extension: selected.wasm_extension,
        verified_bytes: Some(selected.bytes),
        bundle_plugin_id: Some(manifest.plugin_id),
        bundle_lock_baseline: Some(lock_baseline),
        checker: compiled_checker,
        runtime_deps: selected.artifact.runtime_deps,
    })
}

#[allow(clippy::too_many_arguments)]
fn prepare_staged_with_resolver(
    resolver: &UnifiedArtifactResolver,
    key: &str,
    plugin_id: Option<&str>,
    target_abi: Option<&(String, String)>,
    wasm_extension: Option<&WasmBundleExtension>,
    staged_lease: &Arc<StagedFileLease>,
    artifact_kind: ArtifactKind,
    policy: HotReloadPolicy,
    config: &serde_json::Value,
    inject: &[InjectEntry],
    checker: Option<Arc<PermissionChecker>>,
    permission_store: Option<&Arc<RwLock<HostPermissionStore>>>,
    runtime_deps: Option<&RuntimeDeps>,
) -> Result<PreparedPlugin, HotReloadError> {
    let staged_path = staged_lease.path();
    resolver.register_artifact_path(key, staged_path);
    resolver.register_plugin_id(key, plugin_id.map(str::to_owned));
    match target_abi {
        Some(pair) => resolver.register_target_abi(key, pair.clone()),
        None => resolver.unregister_target_abi(key),
    }
    resolver.register_wasm_extension(key, wasm_extension.cloned());
    resolver.register_permission_checker(key, checker.clone());

    // Single-stage loading for `StabbyCdylib`: enforce native-load policy once here
    // (since this path bypasses `resolver.resolve`) and share `Arc<StagedFileLease>`
    // directly with `StabbyLoadedLibrary` without copying a second time.
    if artifact_kind == ArtifactKind::StabbyCdylib {
        let effective_id = plugin_id.unwrap_or(key);
        ensure_native_load_allowed_for(
            permission_store,
            checker.as_deref(),
            effective_id,
            staged_path,
        )?;
        let container_root = resolver.container_root();
        let compiled_checker = ensure_default_checker(
            checker,
            permission_store,
            resolver.host_env().permission_interner(),
            container_root.as_deref(),
            effective_id,
        )?;
        let authority = compiled_checker
            .map(|checker| Arc::new(cordis_permissions::PluginAuthority::new(checker)))
            .unwrap_or_else(|| {
                resolver
                    .host_env()
                    .default_restricted_authority(effective_id)
            });
        let runtime_store = resolver.runtime_store();
        return Ok(prepare_stabby_executor(
            StabbyLoadSource::StagedLease(Arc::clone(staged_lease)),
            staged_path,
            policy.stabby_unload_policy,
            resolver.native_abi_table(),
            authority,
            runtime_store.as_ref(),
            runtime_deps,
            config.clone(),
            inject,
        )?);
    }

    if artifact_kind == ArtifactKind::CAbiCdylib {
        let effective_id = plugin_id.unwrap_or(key);
        ensure_native_load_allowed_for(
            permission_store,
            checker.as_deref(),
            effective_id,
            staged_path,
        )?;
        let container_root = resolver.container_root();
        let compiled_checker = ensure_default_checker(
            checker,
            permission_store,
            resolver.host_env().permission_interner(),
            container_root.as_deref(),
            effective_id,
        )?;
        let authority = compiled_checker
            .map(|checker| Arc::new(cordis_permissions::PluginAuthority::new(checker)))
            .unwrap_or_else(|| {
                resolver
                    .host_env()
                    .default_restricted_authority(effective_id)
            });
        let config_bytes = serde_json::to_vec(config).map_err(|err| {
            HotReloadError::Routing(ArtifactRoutingError::ConfigSerialize {
                key: key.to_owned(),
                source: err,
            })
        })?;
        let runtime_store = resolver.runtime_store();
        return Ok(prepare_c_abi_executor(
            resolver.c_abi_executor(),
            key,
            staged_path,
            staged_path,
            policy.c_abi_unload_policy,
            authority,
            runtime_store.as_ref(),
            runtime_deps,
            config_bytes,
            inject,
        )?);
    }

    let mut entry = PluginEntry::new(config.clone());
    entry.key = Some(key.to_owned());
    entry.inject = inject.to_vec();
    let req = PluginRequest::from_entry(&entry);
    match resolver.resolve(req) {
        Ok(Some(prepared)) => Ok(prepared),
        Ok(None) => Err(HotReloadError::Routing(
            ArtifactRoutingError::UnsupportedArtifact {
                path: staged_path.to_path_buf(),
            },
        )),
        Err(ArtifactRoutingError::Permission(perm)) => Err(HotReloadError::Permission(perm)),
        Err(other) => Err(HotReloadError::Routing(other)),
    }
}
