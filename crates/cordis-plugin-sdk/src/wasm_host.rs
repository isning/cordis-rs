//! Resource-based host import bridge and `< 4 KiB` single-threaded async
//! executor for `wasm32` (`cordis:plugin@0.4.0` Wasm Component guests).
//!
//! - Zero `tokio` dependency on `wasm32` and zero `std::any::Any` downcasting.
//! - Opaque RAII resource handles (`WasmContextResource`,
//!   `WasmRegistrationResource`, `WasmServiceRealmResource`,
//!   `WasmScopeResource`, `WasmStreamTxResource`, `WasmStreamRxResource`)
//!   backed by [`OpaqueSlotLease`] + [`TypedHandleSlab`] and aligned 1-to-1
//!   with `wit/cordis-plugin.wit`.
//! - Consolidates guest callback and cleanup tables into [`WasmPluginRuntime`]
//!   passing [`AbiBytes`] end-to-end.

#[cfg(target_arch = "wasm32")]
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
#[cfg(target_arch = "wasm32")]
use std::rc::{Rc, Weak as RcWeak};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Weak as ArcWeak};
use std::task::{Context as TaskContext, Poll, Waker};
#[cfg(target_arch = "wasm32")]
use std::task::{RawWaker, RawWakerVTable};

use cordis_permissions_contract::ContainerDirKind;
use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::v1::{AbiStatusCode, CodecMask, ContractFingerprint, LogLevel, WireCodec};

use crate::BoxFuture;
use crate::error::{PluginError, PluginResult};

static NEXT_TYPED_SLAB_ID: AtomicU64 = AtomicU64::new(1);

/// WIT `cordis:plugin/types@0.4.0#event-role` listener role.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum WasmEventRole {
    /// Fire-and-forget observer (`event-role::observer`).
    Observer = 0,
    /// Query responder (`event-role::responder`).
    Responder = 1,
    /// Waterfall mapper (`event-role::mapper`).
    Mapper = 2,
}

/// WIT `cordis:plugin/types@0.4.0#listener-flags` bitflags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct WasmListenerFlags {
    /// Listen globally across scopes.
    pub global: bool,
    /// Prepend listener ahead of existing listeners.
    pub prepend: bool,
    /// Automatically remove listener after first invocation.
    pub once: bool,
}

/// WIT `cordis:plugin/types@0.4.0#close-reason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum WasmCloseReason {
    /// Normal plugin disposal.
    Dispose = 0,
    /// Rollback after failed activation.
    Rollback = 1,
    /// Explicit cancellation.
    Cancel = 2,
    /// Guest trap teardown.
    Trap = 3,
}

/// Visible Portable Service entry returned by [`WasmHostOps::list_portable_services`]
/// and delivered to `on_portable_service_change`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WasmPortableServiceEntry {
    /// Canonical service name.
    pub name: String,
    /// Advertised portable wire codecs.
    pub codecs: CodecMask,
    /// Optional contract fingerprint.
    pub contract_fingerprint: Option<ContractFingerprint>,
}

/// Static plugin descriptor returned to Wasm Component hosts (`cordis:plugin@0.4.0`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WasmPluginDescriptor {
    /// Canonical plugin ID.
    pub id: String,
    /// Display name.
    pub name: String,
    /// SemVer version.
    pub version: String,
    /// Supported portable wire codecs.
    pub codecs: Vec<WireCodec>,
    /// Required injected service names.
    pub inject: Vec<String>,
    /// Optional JSON permissions manifest (`None` when no permissions are declared).
    pub permissions_json: Option<String>,
    /// Optional relative locales directory path (`None` when unused).
    pub locales: Option<String>,
}

/// Zero-`Any` RAII slot lease referencing an entry inside a [`TypedHandleSlab`].
///
/// When the last strong [`Arc<OpaqueSlotLease>`] drops, the owning slab
/// deterministically removes and drops the underlying resource outside its lock.
pub struct OpaqueSlotLease {
    table_id: u64,
    slot_id: u64,
    release: Option<Box<dyn FnOnce(u64) + Send + Sync>>,
}

impl core::fmt::Debug for OpaqueSlotLease {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("OpaqueSlotLease")
            .field("table_id", &self.table_id)
            .field("slot_id", &self.slot_id)
            .finish()
    }
}

impl OpaqueSlotLease {
    /// Returns the unique identifier of the [`TypedHandleSlab`] that minted this lease.
    #[must_use]
    pub const fn table_id(&self) -> u64 {
        self.table_id
    }

    /// Returns the non-zero slot identifier inside the owning [`TypedHandleSlab`].
    #[must_use]
    pub const fn slot_id(&self) -> u64 {
        self.slot_id
    }
}

impl Drop for OpaqueSlotLease {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release(self.slot_id);
        }
    }
}

struct TypedSlabInner<T> {
    table_id: u64,
    next_slot_id: AtomicU64,
    slots: crate::sync_lock::FastMutex<HashMap<u64, T>>,
}

/// Type-safe `(table_id, slot_id)` handle table replacing `dyn Any` resource downcasting.
pub struct TypedHandleSlab<T: Send + Sync + 'static> {
    inner: Arc<TypedSlabInner<T>>,
}

impl<T: Send + Sync + 'static> Clone for TypedHandleSlab<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T: Send + Sync + 'static> Default for TypedHandleSlab<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Send + Sync + 'static> TypedHandleSlab<T> {
    /// Creates an empty [`TypedHandleSlab`] with a fresh monotonic `table_id`.
    #[must_use]
    pub fn new() -> Self {
        let table_id = NEXT_TYPED_SLAB_ID.fetch_add(1, Ordering::Relaxed);
        Self {
            inner: Arc::new(TypedSlabInner {
                table_id,
                next_slot_id: AtomicU64::new(1),
                slots: crate::sync_lock::FastMutex::new(HashMap::new()),
            }),
        }
    }

    /// Returns this slab's unique `table_id`.
    #[must_use]
    pub fn table_id(&self) -> u64 {
        self.inner.table_id
    }

    /// Returns the number of currently live entries in this slab.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.slots.lock().len()
    }

    /// Returns `true` when this slab holds no live entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Inserts `value` and returns an RAII [`OpaqueSlotLease`] that releases the
    /// slot when its final reference is dropped.
    #[must_use]
    pub fn insert(&self, value: T) -> Arc<OpaqueSlotLease> {
        let slot_id = {
            let mut guard = self.inner.slots.lock();
            let id = loop {
                let candidate = self.inner.next_slot_id.fetch_add(1, Ordering::Relaxed);
                if candidate != 0 && !guard.contains_key(&candidate) {
                    break candidate;
                }
            };
            guard.insert(id, value);
            id
        };
        let weak: ArcWeak<TypedSlabInner<T>> = Arc::downgrade(&self.inner);
        Arc::new(OpaqueSlotLease {
            table_id: self.inner.table_id,
            slot_id,
            release: Some(Box::new(move |id| {
                if let Some(slab) = weak.upgrade() {
                    let removed = slab.slots.lock().remove(&id);
                    drop(removed);
                }
            })),
        })
    }

    /// Borrows the value referenced by `lease`, failing closed with
    /// [`AbiStatusCode::InvalidArg`] if `lease` came from another slab or was
    /// already released.
    pub fn with<R>(&self, lease: &OpaqueSlotLease, f: impl FnOnce(&T) -> R) -> PluginResult<R> {
        if lease.table_id != self.inner.table_id {
            return Err(PluginError::with_status(
                AbiStatusCode::InvalidArg,
                format!(
                    "handle table mismatch: expected slab {}, got {}",
                    self.inner.table_id, lease.table_id
                ),
            ));
        }
        let guard = self.inner.slots.lock();
        let val = guard.get(&lease.slot_id).ok_or_else(|| {
            PluginError::with_status(
                AbiStatusCode::InvalidArg,
                format!("stale or unknown handle slot {}", lease.slot_id),
            )
        })?;
        Ok(f(val))
    }

    /// Borrows a batch of values referenced by `leases` under a single slab lock,
    /// failing closed with [`AbiStatusCode::InvalidArg`] on any foreign `table_id`
    /// or missing `slot_id`.
    pub fn with_many<R>(
        &self,
        leases: &[&OpaqueSlotLease],
        f: impl FnOnce(&[&T]) -> R,
    ) -> PluginResult<R> {
        for lease in leases {
            if lease.table_id != self.inner.table_id {
                return Err(PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    format!(
                        "handle table mismatch: expected slab {}, got {}",
                        self.inner.table_id, lease.table_id
                    ),
                ));
            }
        }
        let guard = self.inner.slots.lock();
        let mut refs = Vec::with_capacity(leases.len());
        for lease in leases {
            let val = guard.get(&lease.slot_id).ok_or_else(|| {
                PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    format!("stale or unknown handle slot {}", lease.slot_id),
                )
            })?;
            refs.push(val);
        }
        Ok(f(&refs))
    }
}

/// Opaque RAII `registration` resource handle (`wit: host.registration`).
///
/// Dropping this handle automatically withdraws the service publication,
/// event subscription, or portable catalog observer on the host.
pub trait WasmRegistrationOps: Send + Sync + 'static {
    /// Explicitly withdraws the registration early.
    fn unregister(&self) -> PluginResult<()>;
}

/// Owned RAII wrapper around [`WasmRegistrationOps`].
pub struct WasmRegistrationResource {
    inner: Box<dyn WasmRegistrationOps>,
}

impl WasmRegistrationResource {
    /// Wraps a host-provided registration implementation.
    #[must_use]
    pub fn new(inner: impl WasmRegistrationOps) -> Self {
        Self {
            inner: Box::new(inner),
        }
    }

    /// Explicitly withdraws the registration early.
    pub fn unregister(&self) -> PluginResult<()> {
        self.inner.unregister()
    }
}

/// Owned RAII `service-realm` resource handle backed by an [`OpaqueSlotLease`].
#[derive(Clone, Debug)]
pub struct WasmServiceRealmResource {
    lease: Arc<OpaqueSlotLease>,
}

impl WasmServiceRealmResource {
    /// Wraps a [`TypedHandleSlab`] slot lease into a [`WasmServiceRealmResource`].
    #[must_use]
    pub const fn from_lease(lease: Arc<OpaqueSlotLease>) -> Self {
        Self { lease }
    }

    /// Returns the underlying [`OpaqueSlotLease`].
    #[must_use]
    pub fn lease(&self) -> &OpaqueSlotLease {
        &self.lease
    }
}

/// Owned RAII `scope` resource handle backed by an [`OpaqueSlotLease`].
#[derive(Clone, Debug)]
pub struct WasmScopeResource {
    lease: Arc<OpaqueSlotLease>,
}

impl WasmScopeResource {
    /// Wraps a [`TypedHandleSlab`] slot lease into a [`WasmScopeResource`].
    #[must_use]
    pub const fn from_lease(lease: Arc<OpaqueSlotLease>) -> Self {
        Self { lease }
    }

    /// Returns the underlying [`OpaqueSlotLease`].
    #[must_use]
    pub fn lease(&self) -> &OpaqueSlotLease {
        &self.lease
    }
}

/// Opaque RAII `stream-tx` resource (`wit: host.stream-tx`).
pub trait WasmStreamTxOps: Send + Sync + 'static {
    /// Sends a codec-tagged frame.
    fn send(&self, codec: WireCodec, payload: AbiBytes) -> PluginResult<()>;
    /// Closes this stream sender.
    fn close(&self) -> PluginResult<()>;
}

/// Owned RAII wrapper around [`WasmStreamTxOps`].
pub struct WasmStreamTxResource {
    inner: Arc<dyn WasmStreamTxOps>,
    closed: AtomicBool,
}

impl WasmStreamTxResource {
    /// Wraps a host-provided stream sender implementation.
    #[must_use]
    pub fn new(inner: impl WasmStreamTxOps) -> Self {
        Self {
            inner: Arc::new(inner),
            closed: AtomicBool::new(false),
        }
    }

    /// Sends a codec-tagged frame.
    pub fn send(&self, codec: WireCodec, payload: AbiBytes) -> PluginResult<()> {
        self.inner.send(codec, payload)
    }

    /// Closes this stream sender idempotently.
    pub fn close(&self) -> PluginResult<()> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        self.inner.close()
    }
}

impl Drop for WasmStreamTxResource {
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let _ = self.inner.close();
        }
    }
}

/// Opaque RAII `stream-rx` resource (`wit: host.stream-rx`).
pub trait WasmStreamRxOps: Send + Sync + 'static {
    /// Receives the next codec-tagged frame (`None` = EOF).
    fn recv(&self) -> PluginResult<Option<(WireCodec, AbiBytes)>>;
    /// Grants additional producer credit.
    fn grant(&self, credit: u32) -> PluginResult<()>;
    /// Closes this stream receiver.
    fn close(&self) -> PluginResult<()>;
    /// Exports this stream receiver for cross-boundary transfer, returning
    /// `(rx_handle, transfer_token)`.
    fn export(&self) -> PluginResult<(u64, u64)> {
        Err(PluginError::with_status(
            AbiStatusCode::Unavailable,
            "host Wasm runtime does not support exporting stream-rx resources",
        ))
    }
}

/// Owned RAII wrapper around [`WasmStreamRxOps`].
pub struct WasmStreamRxResource {
    inner: Arc<dyn WasmStreamRxOps>,
    closed: AtomicBool,
}

impl WasmStreamRxResource {
    /// Wraps a host-provided stream receiver implementation.
    #[must_use]
    pub fn new(inner: impl WasmStreamRxOps) -> Self {
        Self {
            inner: Arc::new(inner),
            closed: AtomicBool::new(false),
        }
    }

    /// Receives the next codec-tagged frame (`None` = EOF).
    pub fn recv(&self) -> PluginResult<Option<(WireCodec, AbiBytes)>> {
        self.inner.recv()
    }

    /// Grants additional producer credit.
    pub fn grant(&self, credit: u32) -> PluginResult<()> {
        self.inner.grant(credit)
    }

    /// Closes this stream receiver idempotently.
    pub fn close(&self) -> PluginResult<()> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        self.inner.close()
    }

    /// Exports this stream receiver for cross-boundary transfer, returning
    /// `(rx_handle, transfer_token)` and disarming local drop-close on success.
    pub fn export(&self) -> PluginResult<(u64, u64)> {
        if self.closed.load(Ordering::Acquire) {
            return Err(PluginError::with_status(
                AbiStatusCode::InvalidArg,
                "stream-rx is already closed or exported",
            ));
        }
        let exported = self.inner.export()?;
        self.disarm_drop_close();
        Ok(exported)
    }

    /// Disarms auto-close on drop when ownership of the underlying host stream
    /// handle has been transferred across an ABI boundary.
    pub(crate) fn disarm_drop_close(&self) {
        self.closed.store(true, Ordering::Release);
    }
}

impl Drop for WasmStreamRxResource {
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let _ = self.inner.close();
        }
    }
}

/// Resource-based WIT `cordis:plugin/host@0.4.0#context` operations.
///
/// Every method maps 1-to-1 to `resource context` in `wit/cordis-plugin.wit`.
pub trait WasmHostOps: Send + Sync + 'static {
    /// `context.generation() -> u64`
    fn generation(&self) -> u64;

    /// `context.provide-service(service-name, contract-fingerprint, codecs, callback-id)`
    fn provide_service(
        &self,
        service_name: &str,
        contract_fingerprint: Option<ContractFingerprint>,
        codecs: CodecMask,
        callback_id: u32,
    ) -> PluginResult<WasmRegistrationResource>;

    /// `context.service-codec-mask(service-name) -> result<u8, plugin-error>`
    fn service_codec_mask(&self, service_name: &str) -> PluginResult<CodecMask>;

    /// `context.list-portable-services() -> result<list<portable-service-entry>, plugin-error>`
    fn list_portable_services(&self) -> PluginResult<Vec<WasmPortableServiceEntry>> {
        Ok(Vec::new())
    }

    /// `context.observe-portable-services(callback-id) -> result<registration, plugin-error>`
    fn observe_portable_services(
        &self,
        _callback_id: u32,
    ) -> PluginResult<WasmRegistrationResource> {
        Err(PluginError::with_status(
            AbiStatusCode::Unavailable,
            "host Wasm runtime does not support portable service observation",
        ))
    }

    /// `context.call-service(service-name, contract-fingerprint, codec, method, payload)`
    fn call_service(
        &self,
        service_name: &str,
        contract_fingerprint: Option<ContractFingerprint>,
        codec: WireCodec,
        method: &str,
        payload: AbiBytes,
    ) -> PluginResult<(WireCodec, AbiBytes)>;

    /// `context.subscribe-event(event-name, role, codecs, callback-id, flags)`
    fn subscribe_event(
        &self,
        event_name: &str,
        role: WasmEventRole,
        codecs: CodecMask,
        callback_id: u32,
        flags: WasmListenerFlags,
    ) -> PluginResult<WasmRegistrationResource>;

    /// `context.subscribe-event-prefix(prefix, codecs, callback-id, flags)`
    fn subscribe_event_prefix(
        &self,
        _prefix: &str,
        _codecs: CodecMask,
        _callback_id: u32,
        _flags: WasmListenerFlags,
    ) -> PluginResult<WasmRegistrationResource> {
        Err(PluginError::with_status(
            AbiStatusCode::Unavailable,
            "host Wasm runtime does not support prefix event subscriptions",
        ))
    }

    /// `context.event-codec-mask(event-name, target-scope) -> u8`
    fn event_codec_mask(
        &self,
        _event_name: &str,
        _target_scope: Option<&WasmScopeResource>,
    ) -> CodecMask {
        CodecMask::ALL
    }

    /// `context.emit-event(event-name, target-scope, codec, payload, origin-tag)`
    fn emit_event(
        &self,
        event_name: &str,
        target_scope: Option<&WasmScopeResource>,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: Option<u64>,
    ) -> PluginResult<()>;

    /// `context.query-event(event-name, target-scope, codec, payload, origin-tag)`
    fn query_event(
        &self,
        event_name: &str,
        target_scope: Option<&WasmScopeResource>,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: Option<u64>,
    ) -> PluginResult<Option<(WireCodec, AbiBytes)>>;

    /// `context.waterfall-event(event-name, target-scope, codec, payload, origin-tag)`
    fn waterfall_event(
        &self,
        event_name: &str,
        target_scope: Option<&WasmScopeResource>,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: Option<u64>,
    ) -> PluginResult<(WireCodec, AbiBytes)>;

    /// `host.new-service-realm()`
    fn new_service_realm(&self) -> PluginResult<WasmServiceRealmResource>;

    /// `context.with-isolated-service(service-name)`
    fn with_isolated_service(&self, service_name: &str) -> PluginResult<WasmContextResource>;

    /// `context.with-service-realms(mappings)`
    fn with_service_realms(
        &self,
        mappings: &[(&str, &WasmServiceRealmResource)],
    ) -> PluginResult<WasmContextResource>;

    /// `context.scope()`
    fn scope(&self) -> PluginResult<WasmScopeResource>;

    /// `context.with-child-scope()`
    fn with_child_scope(&self) -> PluginResult<WasmContextResource>;

    /// `context.log(level, target, message)`
    fn log(&self, level: LogLevel, target: &str, message: &str);

    /// `context.caller-plugin-id() -> option<string>`
    fn caller_plugin_id(&self) -> Option<String>;

    /// `context.caller-has-permission(permission-id) -> bool`
    fn caller_has_permission(&self, permission_id: &str) -> bool;

    /// `context.container-dir(kind) -> result<string, plugin-error>`
    fn container_dir(&self, kind: ContainerDirKind) -> PluginResult<String>;

    /// `context.stream-open(initial-credit) -> result<stream-pair, plugin-error>`
    fn stream_open(
        &self,
        initial_credit: u32,
    ) -> PluginResult<(WasmStreamTxResource, WasmStreamRxResource)>;

    /// `context.attach-stream-rx(rx-handle, transfer-token) -> result<stream-rx, plugin-error>`
    fn attach_stream_rx(
        &self,
        _rx_handle: u64,
        _transfer_token: u64,
    ) -> PluginResult<WasmStreamRxResource> {
        Err(PluginError::with_status(
            AbiStatusCode::Unavailable,
            "host Wasm runtime does not support attaching external stream-rx handles",
        ))
    }

    /// `context.rollback-stream-rx(rx-handle, transfer-token) -> result<_, plugin-error>`
    fn rollback_stream_rx(&self, _rx_handle: u64, _transfer_token: u64) -> PluginResult<()> {
        Err(PluginError::with_status(
            AbiStatusCode::Unavailable,
            "host Wasm runtime does not support rolling back exported stream-rx handles",
        ))
    }
}

/// Owned RAII `context` resource handle (`wit: host.context`).
#[derive(Clone)]
pub struct WasmContextResource {
    ops: Arc<dyn WasmHostOps>,
}

impl WasmContextResource {
    /// Wraps a host-provided [`WasmHostOps`] resource implementation.
    #[must_use]
    pub fn new(ops: Arc<dyn WasmHostOps>) -> Self {
        Self { ops }
    }

    /// Returns the underlying [`WasmHostOps`].
    #[must_use]
    pub fn ops(&self) -> &Arc<dyn WasmHostOps> {
        &self.ops
    }
}

// ---------------------------------------------------------------------------
// Minimal `< 4 KiB` cooperative WasmExecutor (zero tokio, zero Box wakers)
// ---------------------------------------------------------------------------

#[cfg(target_arch = "wasm32")]
mod exec_impl {
    use super::*;

    struct TaskState {
        future: Option<BoxFuture<'static, ()>>,
        queued: bool,
        polling: bool,
        woken_while_polling: bool,
        completed: bool,
    }

    pub(super) struct WasmTask {
        queue: RcWeak<ReadyQueue>,
        state: RefCell<TaskState>,
    }

    pub(super) struct ReadyQueue {
        queue: RefCell<VecDeque<Rc<WasmTask>>>,
    }

    impl ReadyQueue {
        pub(super) fn new() -> Self {
            Self {
                queue: RefCell::new(VecDeque::new()),
            }
        }

        pub(super) fn push(&self, task: Rc<WasmTask>) {
            self.queue.borrow_mut().push_back(task);
        }

        pub(super) fn pop(&self) -> Option<Rc<WasmTask>> {
            self.queue.borrow_mut().pop_front()
        }
    }

    fn wake_task_ref(task: &Rc<WasmTask>) {
        let Some(queue) = task.queue.upgrade() else {
            return;
        };
        let should_push = {
            let mut st = task.state.borrow_mut();
            if st.completed {
                false
            } else if st.polling {
                st.woken_while_polling = true;
                false
            } else if st.queued {
                false
            } else {
                st.queued = true;
                true
            }
        };
        if should_push {
            queue.push(Rc::clone(task));
        }
    }

    struct PollGuard<'a> {
        task: &'a WasmTask,
        armed: bool,
    }

    impl Drop for PollGuard<'_> {
        fn drop(&mut self) {
            if self.armed {
                let mut st = self.task.state.borrow_mut();
                st.polling = false;
                st.completed = true;
                st.woken_while_polling = false;
            }
        }
    }

    fn task_waker(task: &Rc<WasmTask>) -> Waker {
        unsafe fn clone_fn(ptr: *const ()) -> RawWaker {
            // SAFETY: `ptr` was produced by `Rc::into_raw` on a `WasmTask`.
            unsafe { Rc::increment_strong_count(ptr.cast::<WasmTask>()) };
            RawWaker::new(ptr, &VTABLE)
        }
        unsafe fn wake_fn(ptr: *const ()) {
            // SAFETY: `wake_fn` consumes one strong count from `Rc::into_raw`.
            let task = unsafe { Rc::from_raw(ptr.cast::<WasmTask>()) };
            wake_task_ref(&task);
        }
        unsafe fn wake_by_ref_fn(ptr: *const ()) {
            // SAFETY: `ptr` remains live for the duration of `wake_by_ref`.
            unsafe { Rc::increment_strong_count(ptr.cast::<WasmTask>()) };
            let task = unsafe { Rc::from_raw(ptr.cast::<WasmTask>()) };
            wake_task_ref(&task);
        }
        unsafe fn drop_fn(ptr: *const ()) {
            // SAFETY: `drop_fn` consumes one strong count from `Rc::into_raw`.
            unsafe { drop(Rc::from_raw(ptr.cast::<WasmTask>())) };
        }
        static VTABLE: RawWakerVTable =
            RawWakerVTable::new(clone_fn, wake_fn, wake_by_ref_fn, drop_fn);

        let raw = Rc::into_raw(Rc::clone(task)).cast::<()>();
        // SAFETY: Single-threaded `wasm32` `Rc<WasmTask>` pointer managed by `VTABLE`.
        unsafe { Waker::from_raw(RawWaker::new(raw, &VTABLE)) }
    }

    pub(super) type SharedQueue = Rc<ReadyQueue>;

    pub(super) fn new_queue() -> SharedQueue {
        Rc::new(ReadyQueue::new())
    }

    pub(super) fn spawn_task(ready: &SharedQueue, future: BoxFuture<'static, ()>) {
        let task = Rc::new(WasmTask {
            queue: Rc::downgrade(ready),
            state: RefCell::new(TaskState {
                future: Some(future),
                queued: true,
                polling: false,
                woken_while_polling: false,
                completed: false,
            }),
        });
        ready.push(task);
    }

    fn poll_ready_task(ready: &SharedQueue, task: Rc<WasmTask>) {
        let fut_opt = {
            let mut st = task.state.borrow_mut();
            st.queued = false;
            if st.completed || st.polling {
                None
            } else if let Some(fut) = st.future.take() {
                st.polling = true;
                st.woken_while_polling = false;
                Some(fut)
            } else {
                None
            }
        };
        if let Some(mut fut) = fut_opt {
            let mut guard = PollGuard {
                task: &task,
                armed: true,
            };
            let waker = task_waker(&task);
            let mut cx = TaskContext::from_waker(&waker);
            let poll_res = fut.as_mut().poll(&mut cx);
            guard.armed = false;
            drop(guard);
            match poll_res {
                Poll::Ready(()) => {
                    {
                        let mut st = task.state.borrow_mut();
                        st.polling = false;
                        st.completed = true;
                        st.woken_while_polling = false;
                    }
                    drop(fut);
                }
                Poll::Pending => {
                    let requeue = {
                        let mut st = task.state.borrow_mut();
                        st.future = Some(fut);
                        st.polling = false;
                        let woken = core::mem::replace(&mut st.woken_while_polling, false);
                        if woken && !st.queued {
                            st.queued = true;
                            true
                        } else {
                            false
                        }
                    };
                    if requeue {
                        ready.push(task);
                    }
                }
            }
        }
    }

    pub(super) fn block_on<T>(
        ready: &SharedQueue,
        future: impl Future<Output = T>,
    ) -> PluginResult<T> {
        let mut root = Box::pin(future);
        let root_woken = Rc::new(Cell::new(true));

        let root_waker = {
            unsafe fn clone_fn(ptr: *const ()) -> RawWaker {
                // SAFETY: `ptr` was produced by `Rc::into_raw` on `Cell<bool>`.
                unsafe { Rc::increment_strong_count(ptr.cast::<Cell<bool>>()) };
                RawWaker::new(ptr, &ROOT_VTABLE)
            }
            unsafe fn wake_fn(ptr: *const ()) {
                // SAFETY: Consumes one strong count from `Rc::into_raw`.
                let flag = unsafe { Rc::from_raw(ptr.cast::<Cell<bool>>()) };
                flag.set(true);
            }
            unsafe fn wake_by_ref_fn(ptr: *const ()) {
                // SAFETY: `ptr` remains live for `wake_by_ref`.
                let flag = unsafe { &*(ptr.cast::<Cell<bool>>()) };
                flag.set(true);
            }
            unsafe fn drop_fn(ptr: *const ()) {
                // SAFETY: Consumes one strong count from `Rc::into_raw`.
                unsafe { drop(Rc::from_raw(ptr.cast::<Cell<bool>>())) };
            }
            static ROOT_VTABLE: RawWakerVTable =
                RawWakerVTable::new(clone_fn, wake_fn, wake_by_ref_fn, drop_fn);
            let raw = RawWaker::new(
                Rc::into_raw(Rc::clone(&root_woken)).cast::<()>(),
                &ROOT_VTABLE,
            );
            // SAFETY: Single-threaded `wasm32` `Rc<Cell<bool>>` managed by `ROOT_VTABLE`.
            unsafe { Waker::from_raw(raw) }
        };

        loop {
            if root_woken.replace(false) {
                let mut cx = TaskContext::from_waker(&root_waker);
                if let Poll::Ready(val) = root.as_mut().poll(&mut cx) {
                    while let Some(task) = ready.pop() {
                        poll_ready_task(ready, task);
                    }
                    return Ok(val);
                }
            }

            if let Some(task) = ready.pop() {
                poll_ready_task(ready, task);
                continue;
            }

            if !root_woken.get() {
                return Err(PluginError::with_code(
                    "cordis/wasm-pending-deadlock",
                    "WasmExecutor ready queue drained while future remained Pending",
                ));
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod exec_impl {
    use std::task::Wake;

    use super::*;
    use crate::sync_lock::FastMutex;

    struct TaskState {
        future: Option<BoxFuture<'static, ()>>,
        queued: bool,
        polling: bool,
        woken_while_polling: bool,
        completed: bool,
    }

    pub(super) struct WasmTask {
        queue: ArcWeak<ReadyQueue>,
        state: FastMutex<TaskState>,
    }

    pub(super) struct ReadyQueue {
        queue: FastMutex<VecDeque<Arc<WasmTask>>>,
    }

    impl ReadyQueue {
        pub(super) fn new() -> Self {
            Self {
                queue: FastMutex::new(VecDeque::new()),
            }
        }

        pub(super) fn push(&self, task: Arc<WasmTask>) {
            self.queue.lock().push_back(task);
        }

        pub(super) fn pop(&self) -> Option<Arc<WasmTask>> {
            self.queue.lock().pop_front()
        }
    }

    impl Wake for WasmTask {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            let Some(queue) = self.queue.upgrade() else {
                return;
            };
            let should_push = {
                let mut st = self.state.lock();
                if st.completed {
                    false
                } else if st.polling {
                    st.woken_while_polling = true;
                    false
                } else if st.queued {
                    false
                } else {
                    st.queued = true;
                    true
                }
            };
            if should_push {
                queue.push(Arc::clone(self));
            }
        }
    }

    struct RootFlag(AtomicBool);

    impl Wake for RootFlag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }

    struct PollGuard<'a> {
        task: &'a WasmTask,
        armed: bool,
    }

    impl Drop for PollGuard<'_> {
        fn drop(&mut self) {
            if self.armed {
                let mut st = self.task.state.lock();
                st.polling = false;
                st.completed = true;
                st.woken_while_polling = false;
            }
        }
    }

    pub(super) type SharedQueue = Arc<ReadyQueue>;

    pub(super) fn new_queue() -> SharedQueue {
        Arc::new(ReadyQueue::new())
    }

    pub(super) fn spawn_task(ready: &SharedQueue, future: BoxFuture<'static, ()>) {
        let task = Arc::new(WasmTask {
            queue: Arc::downgrade(ready),
            state: FastMutex::new(TaskState {
                future: Some(future),
                queued: true,
                polling: false,
                woken_while_polling: false,
                completed: false,
            }),
        });
        ready.push(task);
    }

    fn poll_ready_task(ready: &SharedQueue, task: Arc<WasmTask>) {
        let fut_opt = {
            let mut st = task.state.lock();
            st.queued = false;
            if st.completed || st.polling {
                None
            } else if let Some(fut) = st.future.take() {
                st.polling = true;
                st.woken_while_polling = false;
                Some(fut)
            } else {
                None
            }
        };
        if let Some(mut fut) = fut_opt {
            let mut guard = PollGuard {
                task: &task,
                armed: true,
            };
            let waker = Waker::from(Arc::clone(&task));
            let mut cx = TaskContext::from_waker(&waker);
            let poll_res = fut.as_mut().poll(&mut cx);
            guard.armed = false;
            drop(guard);
            match poll_res {
                Poll::Ready(()) => {
                    {
                        let mut st = task.state.lock();
                        st.polling = false;
                        st.completed = true;
                        st.woken_while_polling = false;
                    }
                    drop(fut);
                }
                Poll::Pending => {
                    let requeue = {
                        let mut st = task.state.lock();
                        st.future = Some(fut);
                        st.polling = false;
                        let woken = core::mem::replace(&mut st.woken_while_polling, false);
                        if woken && !st.queued {
                            st.queued = true;
                            true
                        } else {
                            false
                        }
                    };
                    if requeue {
                        ready.push(task);
                    }
                }
            }
        }
    }

    pub(super) fn block_on<T>(
        ready: &SharedQueue,
        future: impl Future<Output = T>,
    ) -> PluginResult<T> {
        let mut root = Box::pin(future);
        let root_woken = Arc::new(RootFlag(AtomicBool::new(true)));
        let root_waker = Waker::from(Arc::clone(&root_woken));

        loop {
            if root_woken.0.swap(false, Ordering::AcqRel) {
                let mut cx = TaskContext::from_waker(&root_waker);
                if let Poll::Ready(val) = root.as_mut().poll(&mut cx) {
                    while let Some(task) = ready.pop() {
                        poll_ready_task(ready, task);
                    }
                    return Ok(val);
                }
            }

            if let Some(task) = ready.pop() {
                poll_ready_task(ready, task);
                continue;
            }

            if !root_woken.0.load(Ordering::Acquire) {
                return Err(PluginError::with_code(
                    "cordis/wasm-pending-deadlock",
                    "WasmExecutor ready queue drained while future remained Pending",
                ));
            }
        }
    }
}

/// Minimal cooperative executor for `wasm32` plugins (with zero-`Box` `Wake`
/// backing on native hosts).
///
/// Supports nested reentrant `block_on`, drains remaining ready spawned tasks
/// before returning, and fails fast with `cordis/wasm-pending-deadlock` if the
/// ready queue empties while the root future remains `Pending`.
#[derive(Clone)]
pub struct WasmExecutor {
    ready: exec_impl::SharedQueue,
}

impl Default for WasmExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl WasmExecutor {
    /// Creates a fresh [`WasmExecutor`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            ready: exec_impl::new_queue(),
        }
    }

    /// Spawns a background future onto this executor's ready queue.
    pub fn spawn(&self, future: BoxFuture<'static, ()>) {
        exec_impl::spawn_task(&self.ready, future);
    }

    /// Polls `future` to completion while draining ready spawned tasks.
    pub fn block_on<T>(&self, future: impl Future<Output = T>) -> PluginResult<T> {
        exec_impl::block_on(&self.ready, future)
    }
}

// ---------------------------------------------------------------------------
// Consolidated WasmPluginRuntime (zero shadow stream tables)
// ---------------------------------------------------------------------------

/// Default maximum callbacks per Wasm guest callback table.
pub const MAX_WASM_GUEST_CALLBACKS: usize = 4_096;

/// Erased async handler registered for a guest-provided Portable Service.
pub type WasmServiceHandler = Arc<
    dyn Fn(String, WireCodec, AbiBytes) -> BoxFuture<'static, PluginResult<AbiBytes>> + Send + Sync,
>;

/// Erased async handler registered for a guest-subscribed Event listener.
pub type WasmEventHandler = Arc<
    dyn Fn(
            String,
            WireCodec,
            AbiBytes,
            Option<u64>,
        ) -> BoxFuture<'static, PluginResult<Option<(WireCodec, AbiBytes)>>>
        + Send
        + Sync,
>;

/// Erased async handler registered for a Portable Service catalog observer.
pub type WasmPortableObserverHandler = Arc<
    dyn Fn(String, Option<WasmPortableServiceEntry>) -> BoxFuture<'static, PluginResult<()>>
        + Send
        + Sync,
>;

/// Erased async cleanup callback drained during `dispose` or `reset_for_rehydrate`.
pub type WasmCleanupFn = Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>;

/// Fallible async cleanup callback drained during `dispose` or `reset_for_rehydrate`.
pub type WasmTryCleanupFn = Box<dyn FnOnce() -> BoxFuture<'static, PluginResult<()>> + Send>;

fn fold_cleanup_errors(errors: Vec<PluginError>) -> PluginResult<()> {
    let mut iter = errors.into_iter();
    let Some(mut first) = iter.next() else {
        return Ok(());
    };
    for err in iter {
        let code = if err.code.is_empty() {
            err.status_code().default_code()
        } else {
            err.code.as_str()
        };
        first
            .message
            .push_str(&format!("; [{code}] {}", err.message));
    }
    Err(first)
}

/// Consolidated guest-side runtime state for a Wasm Component plugin instance.
pub struct WasmPluginRuntime {
    next_callback_id: AtomicU32,
    max_callbacks: usize,
    services: crate::sync_lock::FastMutex<
        HashMap<u32, (WasmServiceHandler, Option<WasmRegistrationResource>)>,
    >,
    events: crate::sync_lock::FastMutex<
        HashMap<u32, (WasmEventHandler, Option<WasmRegistrationResource>)>,
    >,
    portable_observers: crate::sync_lock::FastMutex<
        HashMap<
            u32,
            (
                WasmPortableObserverHandler,
                Option<WasmRegistrationResource>,
            ),
        >,
    >,
    cleanups: crate::sync_lock::FastMutex<Vec<WasmTryCleanupFn>>,
}

impl Default for WasmPluginRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl WasmPluginRuntime {
    /// Creates an empty [`WasmPluginRuntime`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_max_callbacks(MAX_WASM_GUEST_CALLBACKS)
    }

    /// Creates an empty [`WasmPluginRuntime`] with an explicit per-table callback cap.
    #[must_use]
    pub fn with_max_callbacks(max_callbacks: usize) -> Self {
        Self {
            next_callback_id: AtomicU32::new(1),
            max_callbacks,
            services: crate::sync_lock::FastMutex::new(HashMap::new()),
            events: crate::sync_lock::FastMutex::new(HashMap::new()),
            portable_observers: crate::sync_lock::FastMutex::new(HashMap::new()),
            cleanups: crate::sync_lock::FastMutex::new(Vec::new()),
        }
    }

    fn alloc_id_in_map<V>(&self, map: &HashMap<u32, V>, table_label: &str) -> PluginResult<u32> {
        if map.len() >= self.max_callbacks {
            return Err(PluginError::with_status(
                AbiStatusCode::QuotaExceeded,
                format!(
                    "Wasm guest {table_label} callback table reached maximum capacity ({})",
                    self.max_callbacks
                ),
            ));
        }
        for _ in 0..=self.max_callbacks.saturating_add(2) {
            let id = self.next_callback_id.fetch_add(1, Ordering::Relaxed);
            if id != 0 && !map.contains_key(&id) {
                return Ok(id);
            }
        }
        Err(PluginError::with_status(
            AbiStatusCode::QuotaExceeded,
            format!("exhausted unoccupied Wasm {table_label} callback IDs"),
        ))
    }

    /// Registers a portable service callback and returns its non-zero `callback_id`.
    pub fn register_service(&self, handler: WasmServiceHandler) -> PluginResult<u32> {
        let mut guard = self.services.lock();
        let id = self.alloc_id_in_map(&guard, "service")?;
        guard.insert(id, (handler, None));
        Ok(id)
    }

    /// Attaches a host [`WasmRegistrationResource`] to an already-registered
    /// service `callback_id`.
    pub fn attach_service_registration(&self, callback_id: u32, reg: WasmRegistrationResource) {
        let dropped_reg = {
            let mut guard = self.services.lock();
            if let Some(entry) = guard.get_mut(&callback_id) {
                entry.1.replace(reg)
            } else {
                Some(reg)
            }
        };
        drop(dropped_reg);
    }

    /// Removes both the service callback and its retained host registration,
    /// dropping the callback outside the lock.
    pub fn take_service_registration(&self, callback_id: u32) -> Option<WasmRegistrationResource> {
        let removed = self.services.lock().remove(&callback_id);
        match removed {
            Some((handler, reg)) => {
                drop(handler);
                reg
            }
            None => None,
        }
    }

    /// Unregisters a portable service callback and drops any retained registration
    /// outside the lock.
    pub fn unregister_service(&self, callback_id: u32) {
        let removed = self.services.lock().remove(&callback_id);
        drop(removed);
    }

    /// Dispatches an inbound `guest.invoke-service` call.
    pub fn invoke_service(
        &self,
        callback_id: u32,
        method: String,
        codec: WireCodec,
        payload: AbiBytes,
    ) -> PluginResult<AbiBytes> {
        let handler = self
            .services
            .lock()
            .get(&callback_id)
            .map(|(h, _)| Arc::clone(h))
            .ok_or_else(|| {
                PluginError::with_status(
                    AbiStatusCode::NotFound,
                    format!("unknown Wasm service callback_id {callback_id}"),
                )
            })?;
        let exec = WasmExecutor::new();
        exec.block_on(handler(method, codec, payload))?
    }

    /// Registers an event callback and returns its non-zero `callback_id`.
    pub fn register_event(&self, handler: WasmEventHandler) -> PluginResult<u32> {
        let mut guard = self.events.lock();
        let id = self.alloc_id_in_map(&guard, "event")?;
        guard.insert(id, (handler, None));
        Ok(id)
    }

    /// Attaches a host [`WasmRegistrationResource`] to an already-registered
    /// event `callback_id`.
    pub fn attach_event_registration(&self, callback_id: u32, reg: WasmRegistrationResource) {
        let dropped_reg = {
            let mut guard = self.events.lock();
            if let Some(entry) = guard.get_mut(&callback_id) {
                entry.1.replace(reg)
            } else {
                Some(reg)
            }
        };
        drop(dropped_reg);
    }

    /// Removes both the event callback and its retained host registration,
    /// dropping the callback outside the lock.
    pub fn take_event_registration(&self, callback_id: u32) -> Option<WasmRegistrationResource> {
        let removed = self.events.lock().remove(&callback_id);
        match removed {
            Some((handler, reg)) => {
                drop(handler);
                reg
            }
            None => None,
        }
    }

    /// Unregisters an event callback and drops any retained registration
    /// outside the lock.
    pub fn unregister_event(&self, callback_id: u32) {
        let removed = self.events.lock().remove(&callback_id);
        drop(removed);
    }

    /// Dispatches an inbound `guest.invoke-event` call.
    pub fn invoke_event(
        &self,
        callback_id: u32,
        event_name: String,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: Option<u64>,
    ) -> PluginResult<Option<(WireCodec, AbiBytes)>> {
        let handler = self
            .events
            .lock()
            .get(&callback_id)
            .map(|(h, _)| Arc::clone(h))
            .ok_or_else(|| {
                PluginError::with_status(
                    AbiStatusCode::NotFound,
                    format!("unknown Wasm event callback_id {callback_id}"),
                )
            })?;
        let exec = WasmExecutor::new();
        exec.block_on(handler(event_name, codec, payload, origin_tag))?
    }

    /// Registers a portable service catalog observer callback and returns its
    /// non-zero `callback_id`.
    pub fn register_portable_observer(
        &self,
        handler: WasmPortableObserverHandler,
    ) -> PluginResult<u32> {
        let mut guard = self.portable_observers.lock();
        let id = self.alloc_id_in_map(&guard, "portable-observer")?;
        guard.insert(id, (handler, None));
        Ok(id)
    }

    /// Attaches a host [`WasmRegistrationResource`] to an already-registered
    /// portable observer `callback_id`.
    pub fn attach_portable_observer_registration(
        &self,
        callback_id: u32,
        reg: WasmRegistrationResource,
    ) {
        let dropped_reg = {
            let mut guard = self.portable_observers.lock();
            if let Some(entry) = guard.get_mut(&callback_id) {
                entry.1.replace(reg)
            } else {
                Some(reg)
            }
        };
        drop(dropped_reg);
    }

    /// Removes both the portable observer callback and its retained host
    /// registration, dropping the callback outside the lock.
    pub fn take_portable_observer_registration(
        &self,
        callback_id: u32,
    ) -> Option<WasmRegistrationResource> {
        let removed = self.portable_observers.lock().remove(&callback_id);
        match removed {
            Some((handler, reg)) => {
                drop(handler);
                reg
            }
            None => None,
        }
    }

    /// Unregisters a portable observer callback and drops any retained
    /// registration outside the lock.
    pub fn unregister_portable_observer(&self, callback_id: u32) {
        let removed = self.portable_observers.lock().remove(&callback_id);
        drop(removed);
    }

    /// Dispatches an inbound `guest.on-portable-service-change` call.
    pub fn on_portable_service_change(
        &self,
        callback_id: u32,
        service_name: String,
        entry: Option<WasmPortableServiceEntry>,
    ) -> PluginResult<()> {
        let handler = self
            .portable_observers
            .lock()
            .get(&callback_id)
            .map(|(h, _)| Arc::clone(h))
            .ok_or_else(|| {
                PluginError::with_status(
                    AbiStatusCode::NotFound,
                    format!("unknown Wasm portable observer callback_id {callback_id}"),
                )
            })?;
        let exec = WasmExecutor::new();
        exec.block_on(handler(service_name, entry))?
    }

    /// Registers an infallible async cleanup hook drained in LIFO order.
    pub fn register_cleanup(&self, cleanup: WasmCleanupFn) {
        self.register_try_cleanup(Box::new(move || {
            let fut = cleanup();
            Box::pin(async move {
                fut.await;
                Ok(())
            })
        }));
    }

    /// Registers a fallible async cleanup hook drained in LIFO order.
    pub fn register_try_cleanup(&self, cleanup: WasmTryCleanupFn) {
        self.cleanups.lock().push(cleanup);
    }

    fn drain_cleanups_and_tables(&self) -> PluginResult<()> {
        let mut cleanups = core::mem::take(&mut *self.cleanups.lock());
        let exec = WasmExecutor::new();
        let mut errors = Vec::new();
        while let Some(cleanup) = cleanups.pop() {
            match exec.block_on(cleanup()) {
                Ok(Ok(())) => {}
                Ok(Err(err)) | Err(err) => errors.push(err),
            }
        }
        let drained_services = core::mem::take(&mut *self.services.lock());
        let drained_events = core::mem::take(&mut *self.events.lock());
        let drained_observers = core::mem::take(&mut *self.portable_observers.lock());
        self.next_callback_id.store(1, Ordering::Release);
        drop(drained_services);
        drop(drained_events);
        drop(drained_observers);
        fold_cleanup_errors(errors)
    }

    /// Resets callback and cleanup tables so a hibernated guest can
    /// deterministically rebuild identical `callback_id` registrations on
    /// `rehydrate()`, propagating all aggregated cleanup failures.
    pub fn reset_for_rehydrate(&self) -> PluginResult<()> {
        self.drain_cleanups_and_tables()
    }

    /// Drains all registered cleanups in LIFO order, resets callback tables
    /// lock-free, and aggregates all cleanup errors.
    pub fn dispose(&self, _reason: WasmCloseReason) -> PluginResult<()> {
        self.drain_cleanups_and_tables()
    }
}

#[cfg(test)]
mod tests;
