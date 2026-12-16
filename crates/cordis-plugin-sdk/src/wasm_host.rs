//! Resource-based host import bridge and `< 4 KiB` single-threaded async
//! executor for `wasm32` (`cordis:plugin@0.3.0` Wasm Component guests).
//!
//! - Zero `tokio` dependency on `wasm32`.
//! - Opaque RAII resource handles (`WasmContextResource`,
//!   `WasmRegistrationResource`, `WasmServiceRealmResource`,
//!   `WasmScopeResource`, `WasmStreamTxResource`, `WasmStreamRxResource`)
//!   aligned 1-to-1 with `wit/cordis-plugin.wit` — zero `u64` handles, zero
//!   `0` root sentinels, and zero `drop-handle`.
//! - Consolidates guest callback and cleanup tables into [`WasmPluginRuntime`]
//!   passing [`AbiBytes`] end-to-end.

#[cfg(target_arch = "wasm32")]
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
#[cfg(target_arch = "wasm32")]
use std::rc::Rc;
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::{Context as TaskContext, Poll, RawWaker, RawWakerVTable, Waker};

use cordis_permissions_contract::ContainerDirKind;
use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::v1::{AbiStatusCode, CodecMask, ContractFingerprint, WireCodec};

use crate::BoxFuture;
use crate::error::{PluginError, PluginResult};

/// WIT `cordis:plugin/types@0.3.0#event-role` listener role.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum WasmEventRole {
    /// Fire-and-forget observer (`event-role::observer`).
    Observer = 0,
    /// Query responder (`event-role::responder`).
    Responder = 1,
    /// Waterfall mapper (`event-role::mapper`).
    Mapper = 2,
    /// Around middleware (`event-role::around`).
    Around = 3,
}

/// WIT `cordis:plugin/types@0.3.0#listener-flags` bitflags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct WasmListenerFlags {
    /// Listen globally across scopes.
    pub global: bool,
    /// Prepend listener ahead of existing listeners.
    pub prepend: bool,
    /// Automatically remove listener after first invocation.
    pub once: bool,
}

/// WIT `cordis:plugin/types@0.3.0#log-level`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum WasmLogLevel {
    /// Error severity.
    Error = 0,
    /// Warning severity.
    Warn = 1,
    /// Info severity.
    Info = 2,
    /// Debug severity.
    Debug = 3,
    /// Trace severity.
    Trace = 4,
}

/// WIT `cordis:plugin/types@0.3.0#close-reason`.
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

/// Static plugin descriptor returned to Wasm Component hosts.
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
    /// JSON permissions manifest (or empty).
    pub permissions_json: String,
    /// Optional locales relative path (or empty).
    pub locales: String,
}

/// Opaque RAII `registration` resource handle (`wit: host.registration`).
///
/// Dropping this handle automatically withdraws the service publication or
/// event subscription on the host.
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

/// Opaque RAII `service-realm` resource handle (`wit: host.service-realm`).
pub trait WasmServiceRealmOps: Send + Sync + 'static {
    /// Returns an opaque identity token for equality/debugging.
    fn as_any(&self) -> &dyn std::any::Any;
}

/// Owned RAII wrapper around [`WasmServiceRealmOps`].
#[derive(Clone)]
pub struct WasmServiceRealmResource {
    inner: Arc<dyn WasmServiceRealmOps>,
}

impl WasmServiceRealmResource {
    /// Wraps a host-provided service realm implementation.
    #[must_use]
    pub fn new(inner: impl WasmServiceRealmOps) -> Self {
        Self {
            inner: Arc::new(inner),
        }
    }

    /// Returns a reference to the underlying realm ops.
    #[must_use]
    pub fn ops(&self) -> &dyn WasmServiceRealmOps {
        self.inner.as_ref()
    }
}

/// Opaque RAII `scope` resource handle (`wit: host.scope`).
pub trait WasmScopeOps: Send + Sync + 'static {
    /// Returns an opaque identity token for equality/debugging.
    fn as_any(&self) -> &dyn std::any::Any;
}

/// Owned RAII wrapper around [`WasmScopeOps`].
#[derive(Clone)]
pub struct WasmScopeResource {
    inner: Arc<dyn WasmScopeOps>,
}

impl WasmScopeResource {
    /// Wraps a host-provided scope implementation.
    #[must_use]
    pub fn new(inner: impl WasmScopeOps) -> Self {
        Self {
            inner: Arc::new(inner),
        }
    }

    /// Returns a reference to the underlying scope ops.
    #[must_use]
    pub fn ops(&self) -> &dyn WasmScopeOps {
        self.inner.as_ref()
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
    closed: std::sync::atomic::AtomicBool,
}

impl WasmStreamTxResource {
    /// Wraps a host-provided stream sender implementation.
    #[must_use]
    pub fn new(inner: impl WasmStreamTxOps) -> Self {
        Self {
            inner: Arc::new(inner),
            closed: std::sync::atomic::AtomicBool::new(false),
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
    /// Returns the underlying host stream handle if transferable across ABI boundaries.
    fn raw_handle(&self) -> Option<u64> {
        None
    }
}

/// Owned RAII wrapper around [`WasmStreamRxOps`].
pub struct WasmStreamRxResource {
    inner: Arc<dyn WasmStreamRxOps>,
    closed: std::sync::atomic::AtomicBool,
}

impl WasmStreamRxResource {
    /// Wraps a host-provided stream receiver implementation.
    #[must_use]
    pub fn new(inner: impl WasmStreamRxOps) -> Self {
        Self {
            inner: Arc::new(inner),
            closed: std::sync::atomic::AtomicBool::new(false),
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

    /// Returns the underlying host stream handle if transferable across ABI boundaries.
    #[must_use]
    pub fn raw_handle(&self) -> Option<u64> {
        self.inner.raw_handle()
    }

    /// Closes this stream receiver idempotently.
    pub fn close(&self) -> PluginResult<()> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        self.inner.close()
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

/// Resource-based WIT `cordis:plugin/host@0.3.0#context` operations.
///
/// Every method maps 1-to-1 to `resource context` in `wit/cordis-plugin.wit`,
/// with zero `u64` handles, zero `0` root sentinels, and automatic RAII drops.
pub trait WasmHostOps: Send + Sync + 'static {
    /// `context.generation() -> u64`
    fn generation(&self) -> u64;

    /// `context.provide-service(service-name, contract-fingerprint, codecs, callback-id)`
    fn provide_service(
        &self,
        service_name: &str,
        contract_fingerprint: ContractFingerprint,
        codecs: CodecMask,
        callback_id: u32,
    ) -> PluginResult<WasmRegistrationResource>;

    /// `context.negotiate-service-codec(service-name, contract-fingerprint, preferred-codecs)`
    fn negotiate_service_codec(
        &self,
        service_name: &str,
        contract_fingerprint: ContractFingerprint,
        preferred_codecs: &[WireCodec],
    ) -> PluginResult<WireCodec>;

    /// `context.call-service(service-name, contract-fingerprint, codec, method, payload)`
    fn call_service(
        &self,
        service_name: &str,
        contract_fingerprint: ContractFingerprint,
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

    /// `context.emit-event(event-name, scoped, codec, payload, origin-tag)`
    fn emit_event(
        &self,
        event_name: &str,
        scoped: bool,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: Option<u64>,
    ) -> PluginResult<()>;

    /// `context.query-event(event-name, scoped, codec, payload, origin-tag)`
    fn query_event(
        &self,
        event_name: &str,
        scoped: bool,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: Option<u64>,
    ) -> PluginResult<Option<(WireCodec, AbiBytes)>>;

    /// `context.waterfall-event(event-name, scoped, codec, payload, origin-tag)`
    fn waterfall_event(
        &self,
        event_name: &str,
        scoped: bool,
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
    fn log(&self, level: WasmLogLevel, target: &str, message: &str);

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

    /// Attaches an incoming transferable stream receiver handle when supported
    /// by the host runtime (`S5`).
    fn attach_stream_rx(&self, _handle: u64) -> PluginResult<WasmStreamRxResource> {
        Err(PluginError::with_status(
            AbiStatusCode::Unavailable,
            "host Wasm runtime does not support attaching external stream-rx handles",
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
// Minimal `< 4 KiB` cooperative WasmExecutor (zero tokio)
// ---------------------------------------------------------------------------
//
// On `wasm32`, single-threaded `Rc`/`Cell`/`RefCell` keeps footprint tiny.
// On non-`wasm32` hosts, `Arc<AtomicBool>` and `Arc<FastMutex<VecDeque<...>>>`
// ensure `std::task::Waker` is genuinely `Send + Sync` sound across threads.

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

    fn wake_task(queue: &ReadyQueue, task: Rc<WasmTask>) {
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
            queue.push(task);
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

    struct TaskWakeData {
        queue: Rc<ReadyQueue>,
        task: Rc<WasmTask>,
    }

    fn task_waker(queue: &Rc<ReadyQueue>, task: &Rc<WasmTask>) -> Waker {
        unsafe fn clone_fn(ptr: *const ()) -> RawWaker {
            let data = unsafe { &*(ptr as *const TaskWakeData) };
            let cloned = Box::into_raw(Box::new(TaskWakeData {
                queue: Rc::clone(&data.queue),
                task: Rc::clone(&data.task),
            })) as *const ();
            RawWaker::new(cloned, &VTABLE)
        }
        unsafe fn wake_fn(ptr: *const ()) {
            let data = unsafe { Box::from_raw(ptr as *mut TaskWakeData) };
            wake_task(&data.queue, data.task);
        }
        unsafe fn wake_by_ref_fn(ptr: *const ()) {
            let data = unsafe { &*(ptr as *const TaskWakeData) };
            wake_task(&data.queue, Rc::clone(&data.task));
        }
        unsafe fn drop_fn(ptr: *const ()) {
            unsafe { drop(Box::from_raw(ptr as *mut TaskWakeData)) };
        }
        static VTABLE: RawWakerVTable =
            RawWakerVTable::new(clone_fn, wake_fn, wake_by_ref_fn, drop_fn);

        let data = Box::into_raw(Box::new(TaskWakeData {
            queue: Rc::clone(queue),
            task: Rc::clone(task),
        })) as *const ();
        // SAFETY: `wasm32` is single-threaded and `VTABLE` upholds all ownership invariants.
        unsafe { Waker::from_raw(RawWaker::new(data, &VTABLE)) }
    }

    pub(super) type SharedQueue = Rc<ReadyQueue>;

    pub(super) fn new_queue() -> SharedQueue {
        Rc::new(ReadyQueue::new())
    }

    pub(super) fn spawn_task(ready: &SharedQueue, future: BoxFuture<'static, ()>) {
        let task = Rc::new(WasmTask {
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

    pub(super) fn block_on<T>(ready: &SharedQueue, future: impl Future<Output = T>) -> PluginResult<T> {
        let mut root = Box::pin(future);
        let root_woken = Rc::new(Cell::new(true));

        let root_waker = {
            unsafe fn clone_fn(ptr: *const ()) -> RawWaker {
                let flag = unsafe { Rc::from_raw(ptr as *const Cell<bool>) };
                let cloned = Rc::clone(&flag);
                let _ = Rc::into_raw(flag);
                RawWaker::new(Rc::into_raw(cloned) as *const (), &ROOT_VTABLE)
            }
            unsafe fn wake_fn(ptr: *const ()) {
                let flag = unsafe { Rc::from_raw(ptr as *const Cell<bool>) };
                flag.set(true);
            }
            unsafe fn wake_by_ref_fn(ptr: *const ()) {
                let flag = unsafe { &*(ptr as *const Cell<bool>) };
                flag.set(true);
            }
            unsafe fn drop_fn(ptr: *const ()) {
                unsafe { drop(Rc::from_raw(ptr as *const Cell<bool>)) };
            }
            static ROOT_VTABLE: RawWakerVTable =
                RawWakerVTable::new(clone_fn, wake_fn, wake_by_ref_fn, drop_fn);
            let raw = RawWaker::new(
                Rc::into_raw(Rc::clone(&root_woken)) as *const (),
                &ROOT_VTABLE,
            );
            // SAFETY: `wasm32` is single-threaded and `ROOT_VTABLE` properly manages `Rc<Cell<bool>>`.
            unsafe { Waker::from_raw(raw) }
        };

        loop {
            if root_woken.replace(false) {
                let mut cx = TaskContext::from_waker(&root_waker);
                if let Poll::Ready(val) = root.as_mut().poll(&mut cx) {
                    return Ok(val);
                }
            }

            if let Some(task) = ready.pop() {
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
                    let waker = task_waker(ready, &task);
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

    fn wake_task(queue: &ReadyQueue, task: Arc<WasmTask>) {
        let should_push = {
            let mut st = task.state.lock();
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
            queue.push(task);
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

    struct TaskWakeData {
        queue: Arc<ReadyQueue>,
        task: Arc<WasmTask>,
    }

    fn task_waker(queue: &Arc<ReadyQueue>, task: &Arc<WasmTask>) -> Waker {
        unsafe fn clone_fn(ptr: *const ()) -> RawWaker {
            let data = unsafe { &*(ptr as *const TaskWakeData) };
            let cloned = Box::into_raw(Box::new(TaskWakeData {
                queue: Arc::clone(&data.queue),
                task: Arc::clone(&data.task),
            })) as *const ();
            RawWaker::new(cloned, &VTABLE)
        }
        unsafe fn wake_fn(ptr: *const ()) {
            let data = unsafe { Box::from_raw(ptr as *mut TaskWakeData) };
            wake_task(&data.queue, data.task);
        }
        unsafe fn wake_by_ref_fn(ptr: *const ()) {
            let data = unsafe { &*(ptr as *const TaskWakeData) };
            wake_task(&data.queue, Arc::clone(&data.task));
        }
        unsafe fn drop_fn(ptr: *const ()) {
            unsafe { drop(Box::from_raw(ptr as *mut TaskWakeData)) };
        }
        static VTABLE: RawWakerVTable =
            RawWakerVTable::new(clone_fn, wake_fn, wake_by_ref_fn, drop_fn);

        let data = Box::into_raw(Box::new(TaskWakeData {
            queue: Arc::clone(queue),
            task: Arc::clone(task),
        })) as *const ();
        // SAFETY: `TaskWakeData` holds `Send + Sync` `Arc`s and `VTABLE` upholds all invariants.
        unsafe { Waker::from_raw(RawWaker::new(data, &VTABLE)) }
    }

    pub(super) type SharedQueue = Arc<ReadyQueue>;

    pub(super) fn new_queue() -> SharedQueue {
        Arc::new(ReadyQueue::new())
    }

    pub(super) fn spawn_task(ready: &SharedQueue, future: BoxFuture<'static, ()>) {
        let task = Arc::new(WasmTask {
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

    pub(super) fn block_on<T>(ready: &SharedQueue, future: impl Future<Output = T>) -> PluginResult<T> {
        let mut root = Box::pin(future);
        let root_woken = Arc::new(AtomicBool::new(true));

        let root_waker = {
            unsafe fn clone_fn(ptr: *const ()) -> RawWaker {
                let flag = unsafe { Arc::from_raw(ptr as *const AtomicBool) };
                let cloned = Arc::clone(&flag);
                let _ = Arc::into_raw(flag);
                RawWaker::new(Arc::into_raw(cloned) as *const (), &ROOT_VTABLE)
            }
            unsafe fn wake_fn(ptr: *const ()) {
                let flag = unsafe { Arc::from_raw(ptr as *const AtomicBool) };
                flag.store(true, Ordering::Release);
            }
            unsafe fn wake_by_ref_fn(ptr: *const ()) {
                let flag = unsafe { &*(ptr as *const AtomicBool) };
                flag.store(true, Ordering::Release);
            }
            unsafe fn drop_fn(ptr: *const ()) {
                unsafe { drop(Arc::from_raw(ptr as *const AtomicBool)) };
            }
            static ROOT_VTABLE: RawWakerVTable =
                RawWakerVTable::new(clone_fn, wake_fn, wake_by_ref_fn, drop_fn);
            let raw = RawWaker::new(
                Arc::into_raw(Arc::clone(&root_woken)) as *const (),
                &ROOT_VTABLE,
            );
            // SAFETY: `Arc<AtomicBool>` is `Send + Sync` and `ROOT_VTABLE` manages refcounts soundly.
            unsafe { Waker::from_raw(raw) }
        };

        loop {
            if root_woken.swap(false, Ordering::AcqRel) {
                let mut cx = TaskContext::from_waker(&root_waker);
                if let Poll::Ready(val) = root.as_mut().poll(&mut cx) {
                    return Ok(val);
                }
            }

            if let Some(task) = ready.pop() {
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
                    let waker = task_waker(ready, &task);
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
                continue;
            }

            if !root_woken.load(Ordering::Acquire) {
                return Err(PluginError::with_code(
                    "cordis/wasm-pending-deadlock",
                    "WasmExecutor ready queue drained while future remained Pending",
                ));
            }
        }
    }
}

/// Minimal cooperative executor for `wasm32` plugins (with `Send + Sync`
/// `Waker` backing on native hosts).
///
/// Supports nested reentrant `block_on` and real `Waker`-driven local tasks.
/// If the ready queue drains while the root future is still `Pending`, fails
/// fast with `cordis/wasm-pending-deadlock` instead of spinning forever.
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
    ///
    /// Returns `Err(PluginError::with_code("cordis/wasm-pending-deadlock", ...))`
    /// if no tasks remain ready and `future` is still `Pending`.
    pub fn block_on<T>(&self, future: impl Future<Output = T>) -> PluginResult<T> {
        exec_impl::block_on(&self.ready, future)
    }
}

// ---------------------------------------------------------------------------
// Consolidated WasmPluginRuntime (replaces 5 global static maps)
// ---------------------------------------------------------------------------

/// Erased async handler registered for a guest-provided Portable Service.
pub type WasmServiceHandler = Arc<
    dyn Fn(String, WireCodec, AbiBytes) -> BoxFuture<'static, PluginResult<AbiBytes>> + Send + Sync,
>;

/// Erased async handler registered for a guest-subscribed Event listener.
pub type WasmEventHandler = Arc<
    dyn Fn(String, WireCodec, AbiBytes) -> BoxFuture<'static, PluginResult<Option<(WireCodec, AbiBytes)>>>
        + Send
        + Sync,
>;

/// Erased async cleanup callback drained during `dispose`.
pub type WasmCleanupFn = Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>;

/// Consolidated guest-side runtime state for a Wasm Component plugin instance.
///
/// Replaces all legacy global callback/cleanup maps and passes [`AbiBytes`]
/// directly without redundant `Vec<u8>` copies.
pub struct WasmPluginRuntime {
    next_callback_id: AtomicU32,
    next_stream_id: std::sync::atomic::AtomicU64,
    services: crate::sync_lock::FastMutex<
        HashMap<u32, (WasmServiceHandler, Option<WasmRegistrationResource>)>,
    >,
    events: crate::sync_lock::FastMutex<
        HashMap<u32, (WasmEventHandler, Option<WasmRegistrationResource>)>,
    >,
    stream_rxs: crate::sync_lock::FastMutex<HashMap<u64, WasmStreamRxResource>>,
    cleanups: crate::sync_lock::FastMutex<Vec<WasmCleanupFn>>,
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
        Self {
            next_callback_id: AtomicU32::new(1),
            next_stream_id: std::sync::atomic::AtomicU64::new(1),
            services: crate::sync_lock::FastMutex::new(HashMap::new()),
            events: crate::sync_lock::FastMutex::new(HashMap::new()),
            stream_rxs: crate::sync_lock::FastMutex::new(HashMap::new()),
            cleanups: crate::sync_lock::FastMutex::new(Vec::new()),
        }
    }

    /// Registers a guest-owned [`WasmStreamRxResource`] for ABI handle transfer (`S5`).
    pub fn register_stream_rx(&self, resource: WasmStreamRxResource) -> u64 {
        loop {
            let id = self.next_stream_id.fetch_add(1, Ordering::Relaxed);
            if id != 0 {
                self.stream_rxs.lock().insert(id, resource);
                return id;
            }
        }
    }

    /// Claims a previously registered [`WasmStreamRxResource`] by handle (`S5`).
    pub fn take_stream_rx(&self, handle: u64) -> Option<WasmStreamRxResource> {
        self.stream_rxs.lock().remove(&handle)
    }

    fn alloc_id(&self) -> u32 {
        loop {
            let id = self.next_callback_id.fetch_add(1, Ordering::Relaxed);
            if id != 0 {
                return id;
            }
        }
    }

    /// Registers a portable service callback and returns its `callback_id`.
    pub fn register_service(&self, handler: WasmServiceHandler) -> u32 {
        let id = self.alloc_id();
        self.services.lock().insert(id, (handler, None));
        id
    }

    /// Attaches a host [`WasmRegistrationResource`] to an already-registered
    /// service `callback_id` so its publication lives for the plugin generation
    /// rather than dropping with `ServicePublicationHandle`.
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
    /// dropping the callback outside the lock and returning the registration so
    /// the caller can `unregister()` it lock-free.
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

    /// Registers an event callback and returns its `callback_id`.
    pub fn register_event(&self, handler: WasmEventHandler) -> u32 {
        let id = self.alloc_id();
        self.events.lock().insert(id, (handler, None));
        id
    }

    /// Attaches a host [`WasmRegistrationResource`] to an already-registered
    /// event `callback_id` so its subscription lives for the plugin generation
    /// rather than dropping with `EventSubscription`.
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
    /// dropping the callback outside the lock and returning the registration so
    /// the caller can `unregister()` it lock-free.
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
        exec.block_on(handler(event_name, codec, payload))?
    }

    /// Registers an async cleanup hook drained in LIFO order during `dispose`.
    pub fn register_cleanup(&self, cleanup: WasmCleanupFn) {
        self.cleanups.lock().push(cleanup);
    }

    /// Resets callback and cleanup tables so a hibernated guest can
    /// deterministically rebuild identical `callback_id` registrations on
    /// `rehydrate()` (`#11`).
    pub fn reset_for_rehydrate(&self) {
        let mut cleanups = core::mem::take(&mut *self.cleanups.lock());
        let exec = WasmExecutor::new();
        while let Some(cleanup) = cleanups.pop() {
            let _ = exec.block_on(cleanup());
        }
        let drained_services = core::mem::take(&mut *self.services.lock());
        let drained_events = core::mem::take(&mut *self.events.lock());
        let drained_streams = core::mem::take(&mut *self.stream_rxs.lock());
        self.next_callback_id.store(1, Ordering::Release);
        drop(drained_services);
        drop(drained_events);
        drop(drained_streams);
    }

    /// Drains all registered cleanups in LIFO order and releases all retained
    /// callback tables and host registrations lock-free.
    pub fn dispose(&self, _reason: WasmCloseReason) -> PluginResult<()> {
        let mut cleanups = {
            let mut guard = self.cleanups.lock();
            core::mem::take(&mut *guard)
        };
        let exec = WasmExecutor::new();
        let mut first_err: Option<PluginError> = None;
        while let Some(cleanup) = cleanups.pop() {
            if let Err(err) = exec.block_on(cleanup())
                && first_err.is_none()
            {
                first_err = Some(err);
            }
        }
        let drained_services = core::mem::take(&mut *self.services.lock());
        let drained_events = core::mem::take(&mut *self.events.lock());
        let drained_streams = core::mem::take(&mut *self.stream_rxs.lock());
        drop(drained_services);
        drop(drained_events);
        drop(drained_streams);
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}
