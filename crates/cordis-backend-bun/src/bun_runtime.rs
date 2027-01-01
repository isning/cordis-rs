use cordis_core::service::{
    PortableFailureReceipt, PortableServiceEndpoint, PortableServiceError, PortableServiceFailure,
    PortableServiceFuture, PortableServiceRef, PortableValueNode, ValuePacket,
};
use cordis_js_wire::{
    PortableCapabilityStreamProjection, PortableCapabilityUnitProjection,
    PortableContractProjection, PortableErrorProjection, PortableEventContractProjection,
    PortableEventErrorProjection, PortableEventRegistrationProjection,
    PortableFailureReceiptProjection, PortableProvideProjection, PortableResolveProjection,
};
#[derive(serde::Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum BunCapabilityHandleProjection {
    Ok { handle: u32 },
    Error { error: PortableErrorProjection },
}
use crate::embedded_bun::{Domain, WorkerExecutor, WorkerProjections};
use cordis_core::__internal::{
    PortableCapabilityCleanup, PortableCapabilityEndpoint, PortableCapabilityError,
    PortableCapabilityFuture, PortableCapabilityOwned, PortableCapabilityRef,
    PortableStreamReceiver, PortableStreamSender,
};
use cordis_core::event::{
    DispatchError, InvocationFailure, ListenerOptions, ListenerRegistration,
    ListenerRegistrationError, ListenerRegistrationId, PortableAroundEndpoint,
    PortableAroundFailure, PortableAroundFuture, PortableEventFailure, PortableNext,
    PortableNextError, PortableQueryEndpoint, PortableQueryFailure, PortableQueryFuture,
    QueryOutcome, Routing,
};
use cordis_core::service::PortableFailureStatus;
use cordis_foreign::{
    ForeignEventRegistrationError, ForeignPortableWaterfallProgress, ForeignPortableWaterfallTail,
    PortableEventDispatchError, PortableWaterfallSuspensionError,
};
use cordis_loader::{
    ManagedLoad,
    package_catalog::PreparedTargetCatalog,
    plan::{EntryId, PluginEntry},
};
use cordis_plugin_abi::ffi_util::{
    BoundedCStrError, bounded_cstr_bytes, ffi_guard, positive_ffi_u32,
};
use cordis_plugin_abi::v1::BoundaryLimits;
use parking_lot::Mutex;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    ffi::{CStr, CString, c_char},
    future::Future,
    num::NonZeroU32,
    path::Path,
    sync::{
        Arc, Weak,
        atomic::{AtomicU32, AtomicUsize, Ordering},
    },
};

const MAX_SERVICE_JSON_BYTES: usize = BoundaryLimits::DEFAULT.max_payload_bytes;
const MAX_EVENT_JSON_BYTES: usize = BoundaryLimits::DEFAULT.max_event_payload_bytes;
const PROVIDER_WAKE_DISPATCH: u8 = 0;
const PROVIDER_WAKE_RETIRE: u8 = 1;
const PORTABLE_SERIALIZE_FALLBACK_JSON: &CStr = c"{\"status\":\"error\",\"error\":{\"kind\":\"invalidPacket\",\"message\":\"portable reply serialization failed\",\"diagnostic\":\"portable reply serialization failed\"}}";

thread_local! {
    static ARMED_DOUBLE_PANIC: Cell<Option<&'static AtomicUsize>> = const { Cell::new(None) };
}

struct DoublePanicPayload(&'static AtomicUsize);

impl Drop for DoublePanicPayload {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
        panic!("secondary panic while dropping FFI panic payload");
    }
}

#[inline]
fn maybe_trigger_armed_double_panic() {
    if let Some(counter) = ARMED_DOUBLE_PANIC.with(Cell::take) {
        counter.fetch_add(1, Ordering::SeqCst);
        std::panic::panic_any(DoublePanicPayload(counter));
    }
}

#[inline]
pub(super) fn bun_ffi_guard<T, F>(fallback: T, f: F) -> T
where
    F: FnOnce() -> T,
{
    ffi_guard(fallback, || {
        maybe_trigger_armed_double_panic();
        f()
    })
}

#[inline]
unsafe fn decode_ffi_json<T: serde::de::DeserializeOwned>(
    ptr: *const c_char,
    max_len: usize,
) -> Option<T> {
    // SAFETY: Caller upholds bounded C-string readability up to NUL or `max_len + 1`.
    let bytes = unsafe { bounded_cstr_bytes(ptr, max_len) }.ok()?;
    BoundaryLimits::validate_json_nesting_depth(bytes, BoundaryLimits::DEFAULT.max_nesting_depth)
        .ok()?;
    serde_json::from_slice(bytes).ok()
}

/// Unsigned three-state status returned by [`remove_portable_event`].
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BunEventRemoveStatus {
    /// Live listener registration was removed during this call (`0`).
    Removed = 0,
    /// Listener registration had already been removed in this generation (`1`).
    AlreadyRemoved = 1,
    /// Handle is unknown, belongs to another generation, or its generation retired (`2`).
    StaleRegistration = 2,
}

// Bun's FFI uses JSON for framing. Carry Float64 as IEEE-754 bits via a single
// closed tagged enum rather than untagged backtracking or letting JSON coerce
// NaN/Infinity to null and negative zero to positive zero.
#[derive(serde::Serialize, serde::Deserialize)]
struct BunPortablePacket {
    root: u32,
    nodes: Vec<BunPortableNode>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "camelCase")]
enum BunPortableNode {
    Unit,
    Boolean(bool),
    Signed(String),
    Unsigned(String),
    Float64(f64),
    Float64Bits([u32; 2]),
    Text(String),
    Bytes(Vec<u8>),
    Sequence(Vec<u32>),
    Fields(Vec<(String, u32)>),
    Variant(String, Option<u32>),
}

impl TryFrom<ValuePacket> for BunPortablePacket {
    type Error = cordis_js_wire::WireProjectionError;

    fn try_from(packet: ValuePacket) -> Result<Self, Self::Error> {
        let nodes = packet
            .nodes
            .into_iter()
            .map(|node| {
                Ok(match node {
                    PortableValueNode::Unit => BunPortableNode::Unit,
                    PortableValueNode::Boolean(value) => BunPortableNode::Boolean(value),
                    PortableValueNode::Signed(value) => BunPortableNode::Signed(value.to_string()),
                    PortableValueNode::Unsigned(value) => {
                        BunPortableNode::Unsigned(value.to_string())
                    }
                    PortableValueNode::Float64(value) => {
                        let bits = value.to_bits();
                        BunPortableNode::Float64Bits([(bits >> 32) as u32, bits as u32])
                    }
                    PortableValueNode::Text(value) => BunPortableNode::Text(value),
                    PortableValueNode::Bytes(value) => BunPortableNode::Bytes(value.to_vec()),
                    PortableValueNode::Sequence(value) => BunPortableNode::Sequence(value),
                    PortableValueNode::Fields(value) => BunPortableNode::Fields(value),
                    PortableValueNode::Variant(case, value) => {
                        BunPortableNode::Variant(case, value)
                    }
                    _ => {
                        return Err(cordis_js_wire::WireProjectionError::type_error(
                            "portable response contains an unsupported node kind",
                        ));
                    }
                })
            })
            .collect::<Result<_, Self::Error>>()?;
        Ok(Self {
            root: packet.root,
            nodes,
        })
    }
}

impl TryFrom<BunPortablePacket> for ValuePacket {
    type Error = cordis_js_wire::WireProjectionError;

    fn try_from(packet: BunPortablePacket) -> Result<Self, Self::Error> {
        let nodes = packet
            .nodes
            .into_iter()
            .map(|node| {
                Ok(match node {
                    BunPortableNode::Unit => PortableValueNode::Unit,
                    BunPortableNode::Boolean(value) => PortableValueNode::Boolean(value),
                    BunPortableNode::Signed(value) => {
                        PortableValueNode::Signed(value.parse().map_err(|_| {
                            cordis_js_wire::WireProjectionError::type_error(
                                "portable signed value is not an i64",
                            )
                        })?)
                    }
                    BunPortableNode::Unsigned(value) => {
                        PortableValueNode::Unsigned(value.parse().map_err(|_| {
                            cordis_js_wire::WireProjectionError::type_error(
                                "portable unsigned value is not a u64",
                            )
                        })?)
                    }
                    BunPortableNode::Float64(value) => PortableValueNode::Float64(value),
                    BunPortableNode::Float64Bits([high, low]) => PortableValueNode::Float64(
                        f64::from_bits((u64::from(high) << 32) | u64::from(low)),
                    ),
                    BunPortableNode::Text(value) => PortableValueNode::Text(value),
                    BunPortableNode::Bytes(value) => PortableValueNode::Bytes(value.into()),
                    BunPortableNode::Sequence(value) => PortableValueNode::Sequence(value),
                    BunPortableNode::Fields(value) => PortableValueNode::Fields(value),
                    BunPortableNode::Variant(case, value) => {
                        PortableValueNode::Variant(case, value)
                    }
                })
            })
            .collect::<Result<_, Self::Error>>()?;
        Ok(Self {
            root: packet.root,
            nodes,
        })
    }
}

#[derive(serde::Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum BunPortableInvoke {
    Ok {
        packet: BunPortablePacket,
    },
    Error {
        error: PortableErrorProjection,
        receipt: Option<PortableFailureReceiptProjection>,
    },
}

#[derive(serde::Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum BunPortableEventQuery {
    Miss,
    Answer { packet: BunPortablePacket },
    Error { error: PortableEventErrorProjection },
}

#[derive(serde::Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum BunPortableWaterfall {
    Tail {
        suspension: u32,
        packet: BunPortablePacket,
    },
    Complete {
        packet: BunPortablePacket,
    },
    Error {
        error: PortableEventErrorProjection,
    },
}

#[derive(serde::Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum BunWaterfallTailOutcome {
    Ok { packet: BunPortablePacket },
    Error { code: String, message: String },
    Next { receipt: u32 },
    Panic { diagnostic: String },
}

#[derive(serde::Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum BunPortableNext {
    Ok {
        packet: BunPortablePacket,
    },
    Error {
        error: PortableEventErrorProjection,
        #[serde(skip_serializing_if = "Option::is_none")]
        receipt: Option<u32>,
    },
}

#[derive(serde::Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum BunCapabilityReceive {
    Item { packet: BunPortablePacket },
    Closed,
    Error { error: PortableErrorProjection },
}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum BunPortableReply {
    Service(BunPortableInvoke),
    Event(BunPortableEventQuery),
    Waterfall(BunPortableWaterfall),
    Next(BunPortableNext),
    CapabilityUnit(PortableCapabilityUnitProjection),
    CapabilityReceive(BunCapabilityReceive),
    CapabilityCall(BunCapabilityCall),
}

#[derive(serde::Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum BunPortableProviderOutcome {
    Miss,
    Next {
        receipt: u32,
    },
    Panic {
        diagnostic: String,
    },
    Ok {
        packet: BunPortablePacket,
    },
    Error {
        code: String,
        message: String,
        receipt: Option<PortableFailureReceiptProjection>,
    },
}

mod claims;
use claims::{AdmittedClaims, BunCapabilityCall, invoke_with_claims};

type ManagedReply = extern "C" fn(i32, i32);
type PortableReply = extern "C" fn(i32);
type ProviderWake = extern "C" fn(u8, u32);
type InterruptWake = extern "C" fn();

#[derive(Default)]
struct ManagedBridge {
    projections: Weak<WorkerProjections>,
    portable: Mutex<PortableConsumer>,
    authority: Mutex<Option<ManagedAuthority>>,
    reply: Mutex<Option<ManagedReply>>,
    package_reply: Mutex<Option<serde_json::Value>>,
}

struct BunStreamReceiver {
    inner: PortableStreamReceiver,
    receive_gate: tokio::sync::Semaphore,
}

impl BunStreamReceiver {
    fn new(inner: PortableStreamReceiver) -> Self {
        Self {
            inner,
            receive_gate: tokio::sync::Semaphore::new(1),
        }
    }
}

struct BunStreamHalf<T> {
    owner: u32,
    pair: u32,
    endpoint: Arc<T>,
}

#[derive(Default)]
struct InstancePortableHandles {
    references: HashSet<u32>,
    provider_calls: HashSet<u32>,
    registrations: HashSet<u32>,
    waterfalls: HashSet<u32>,
    event_failure_receipts: HashSet<u32>,
    capability_owners: HashSet<u32>,
    capability_refs: HashSet<u32>,
    stream_senders: HashSet<u32>,
    stream_receivers: HashSet<u32>,
}

impl InstancePortableHandles {
    fn is_empty(&self) -> bool {
        self.references.is_empty()
            && self.provider_calls.is_empty()
            && self.registrations.is_empty()
            && self.waterfalls.is_empty()
            && self.event_failure_receipts.is_empty()
            && self.capability_owners.is_empty()
            && self.capability_refs.is_empty()
            && self.stream_senders.is_empty()
            && self.stream_receivers.is_empty()
    }
}

#[derive(Default)]
struct RetiredInstanceItems {
    references: Vec<Arc<PortableServiceRef>>,
    provider_calls: Vec<ProviderCall>,
    registrations: Vec<Option<ListenerRegistration>>,
    waterfalls: Vec<ForeignPortableWaterfallTail>,
    event_failure_receipts: Vec<ListenerRegistrationId>,
    capability_owners: Vec<PortableCapabilityOwned>,
    capability_refs: Vec<Arc<PortableCapabilityRef>>,
    stream_senders: Vec<BunStreamHalf<PortableStreamSender>>,
    stream_receivers: Vec<BunStreamHalf<BunStreamReceiver>>,
}

#[derive(Default)]
struct PortableConsumer {
    next: u32,
    references: HashMap<u32, (u32, Arc<PortableServiceRef>)>,
    capability_owners: HashMap<u32, (u32, PortableCapabilityOwned)>,
    capability_refs: HashMap<u32, (u32, Arc<PortableCapabilityRef>)>,
    stream_senders: HashMap<u32, BunStreamHalf<PortableStreamSender>>,
    stream_receivers: HashMap<u32, BunStreamHalf<BunStreamReceiver>>,
    reply: Option<PortableReply>,
    replies: HashMap<u32, BunPortableReply>,
    registrations: HashMap<u32, (u32, Option<ListenerRegistration>)>,
    waterfalls: HashMap<u32, (u32, ForeignPortableWaterfallTail)>,
    provider_wake: Option<ProviderWake>,
    provider_retirements: HashMap<u32, tokio::sync::oneshot::Sender<()>>,
    next_provider_call: u32,
    provider_calls: HashMap<u32, ProviderCall>,
    next_failures: HashMap<u32, (u32, InvocationFailure)>,
    event_failure_receipts: HashMap<u32, (u32, ListenerRegistrationId)>,
    by_instance: HashMap<u32, InstancePortableHandles>,
}

enum CallbackFailure {
    Service(PortableServiceFailure),
    Invocation(InvocationFailure),
    Panic(String),
}

impl From<PortableServiceFailure> for CallbackFailure {
    fn from(error: PortableServiceFailure) -> Self {
        Self::Service(error)
    }
}

type ProviderOutcome = Result<Option<ValuePacket>, CallbackFailure>;

struct ProviderCall {
    instance: u32,
    provider: u32,
    request: Option<BunPortablePacket>,
    next: Option<PortableNext>,
    claims: Option<AdmittedClaims>,
    next_receipts: Vec<u32>,
    outcome: tokio::sync::oneshot::Sender<ProviderOutcome>,
}

struct BunPortableEndpoint {
    bridge: Weak<ManagedBridge>,
    instance: u32,
    provider: u32,
}

fn unavailable_provider() -> PortableServiceFailure {
    PortableServiceFailure {
        code: "portable/js-provider-unavailable".into(),
        message: "Bun provider generation is unavailable".into(),
        receipt: None,
        status: Some(PortableFailureStatus::Unavailable),
    }
}

struct PendingProviderCall {
    bridge: Arc<ManagedBridge>,
    id: u32,
}

impl Drop for PendingProviderCall {
    fn drop(&mut self) {
        let removed = self.bridge.portable.lock().remove_provider_call(self.id);
        drop(removed);
    }
}

impl BunPortableEndpoint {
    fn dispatch(
        &self,
        request: ValuePacket,
        next: Option<PortableNext>,
        claims: Option<AdmittedClaims>,
    ) -> impl Future<Output = ProviderOutcome> + Send + use<> {
        let bridge = self.bridge.clone();
        let instance = self.instance;
        let provider = self.provider;
        async move {
            let bridge = bridge.upgrade().ok_or_else(unavailable_provider)?;
            let request =
                BunPortablePacket::try_from(request).map_err(|error| PortableServiceFailure {
                    code: "portable/js-provider-invalid-packet".into(),
                    message: error.to_string(),
                    receipt: None,
                    status: Some(PortableFailureStatus::InvalidArg),
                })?;
            let (outcome, result) = tokio::sync::oneshot::channel();
            let (id, wake) = {
                let mut portable = bridge.portable.lock();
                let wake = portable.provider_wake.ok_or_else(unavailable_provider)?;
                let id = portable
                    .next_provider_call
                    .checked_add(1)
                    .filter(|&next| next <= i32::MAX as u32)
                    .ok_or_else(unavailable_provider)?;
                portable.next_provider_call = id;
                portable.insert_provider_call(
                    id,
                    ProviderCall {
                        instance,
                        provider,
                        request: Some(request),
                        next,
                        claims,
                        next_receipts: Vec::new(),
                        outcome,
                    },
                );
                (id, wake)
            };
            let _claim = PendingProviderCall { bridge, id };
            wake(PROVIDER_WAKE_DISPATCH, id);
            result
                .await
                .unwrap_or_else(|_| Err(unavailable_provider().into()))
        }
    }
}

impl PortableServiceEndpoint for BunPortableEndpoint {
    fn invoke(&self, request: ValuePacket) -> PortableServiceFuture {
        service_outcome(self.dispatch(request, None, None))
    }

    fn reserve_call(
        &self,
        envelope: &cordis_core::__internal::PortableCallEnvelope,
    ) -> Result<cordis_core::__internal::PortableCallReservation, PortableServiceFailure> {
        claims::reserve(self, envelope)
    }
}

fn service_outcome(
    result: impl Future<Output = ProviderOutcome> + Send + 'static,
) -> PortableServiceFuture {
    Box::pin(async move {
        let packet = result.await.map_err(|error| match error {
            CallbackFailure::Service(error) => error,
            _ => unavailable_provider(),
        })?;
        packet.ok_or_else(|| PortableServiceFailure {
            code: "portable/js-provider-invalid-outcome".into(),
            message: "Bun Service provider did not return a packet".into(),
            receipt: None,
            status: Some(PortableFailureStatus::InvalidArg),
        })
    })
}

impl PortableCapabilityEndpoint for BunPortableEndpoint {
    fn invoke(&self, request: ValuePacket) -> PortableCapabilityFuture {
        PortableServiceEndpoint::invoke(self, request)
    }
}

impl PortableQueryEndpoint for BunPortableEndpoint {
    fn invoke(&self, request: ValuePacket) -> PortableQueryFuture {
        let result = self.dispatch(request, None, None);
        Box::pin(async move {
            result.await.map_err(|error| match error {
                CallbackFailure::Service(error)
                    if error.code == "portable/js-provider-unavailable" =>
                {
                    PortableQueryFailure::ExecutorLifecycle(error.message)
                }
                CallbackFailure::Service(error) => {
                    PortableQueryFailure::Domain(PortableEventFailure {
                        code: error.code,
                        message: error.message,
                    })
                }
                CallbackFailure::Invocation(error) => {
                    PortableQueryFailure::RuntimePanic(error.to_string())
                }
                CallbackFailure::Panic(diagnostic) => {
                    PortableQueryFailure::RuntimePanic(diagnostic)
                }
            })
        })
    }
}

impl PortableAroundEndpoint for BunPortableEndpoint {
    fn invoke(&self, packet: ValuePacket, next: PortableNext) -> PortableAroundFuture {
        let result = self.dispatch(packet, Some(next), None);
        Box::pin(async move {
            result
                .await
                .map_err(|error| match error {
                    CallbackFailure::Service(error)
                        if error.code == "portable/js-provider-unavailable" =>
                    {
                        PortableAroundFailure::ExecutorLifecycle(error.message)
                    }
                    CallbackFailure::Service(error) => {
                        PortableAroundFailure::Domain(PortableEventFailure {
                            code: error.code,
                            message: error.message,
                        })
                    }
                    CallbackFailure::Invocation(error) => PortableAroundFailure::Invocation(error),
                    CallbackFailure::Panic(diagnostic) => {
                        PortableAroundFailure::RuntimePanic(diagnostic)
                    }
                })?
                .ok_or_else(|| {
                    PortableAroundFailure::RuntimePanic(
                        "Bun Around listener did not return a packet".into(),
                    )
                })
        })
    }
}

struct ManagedAuthority {
    load: ManagedLoad,
    catalog: Arc<PreparedTargetCatalog>,
    ids: BTreeMap<String, (EntryId, PluginEntry)>,
}

struct Control {
    wake: Mutex<Option<InterruptWake>>,
    projections: Weak<WorkerProjections>,
    managed: Weak<ManagedBridge>,
}

impl Control {
    fn interrupt(&self) -> anyhow::Result<()> {
        let callback =
            (*self.wake.lock()).ok_or_else(|| anyhow::anyhow!("Bun interrupt is unavailable"))?;
        callback();
        Ok(())
    }
}

struct RuntimeSlot {
    control: Weak<Control>,
    bootstrap: Option<(Weak<WorkerProjections>, Weak<ManagedBridge>)>,
}

static NEXT_RUNTIME_ID: AtomicU32 = AtomicU32::new(1);
static RUNTIMES: Mutex<BTreeMap<NonZeroU32, RuntimeSlot>> = Mutex::new(BTreeMap::new());

fn alloc_runtime_id() -> anyhow::Result<NonZeroU32> {
    let mut current = NEXT_RUNTIME_ID.load(Ordering::Relaxed);
    loop {
        let id = NonZeroU32::new(current)
            .ok_or_else(|| anyhow::anyhow!("Bun runtime identifier space exhausted"))?;
        let next = current
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("Bun runtime identifier space exhausted"))?;
        match NEXT_RUNTIME_ID.compare_exchange_weak(
            current,
            next,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return Ok(id),
            Err(observed) => current = observed,
        }
    }
}

struct RuntimeRegistration(NonZeroU32);

impl Drop for RuntimeRegistration {
    fn drop(&mut self) {
        RUNTIMES.lock().remove(&self.0);
    }
}

fn active_control(runtime_id: u32) -> Option<Arc<Control>> {
    let id = NonZeroU32::new(runtime_id)?;
    RUNTIMES.lock().get(&id)?.control.upgrade()
}

/// Entrypoint #1: install the thread-safe interrupt wake callback for `runtime_id`.
pub extern "C" fn configure_interrupt(runtime_id: u32, wake: Option<InterruptWake>) -> i32 {
    bun_ffi_guard(0, || {
        let Some(wake) = wake else {
            return 0;
        };
        let Some(control) = active_control(runtime_id) else {
            return 0;
        };
        *control.wake.lock() = Some(wake);
        1
    })
}

/// Entrypoint #2: clear the interrupt wake callback for `runtime_id`.
pub extern "C" fn detach_interrupt(runtime_id: u32) {
    bun_ffi_guard((), || {
        if let Some(control) = active_control(runtime_id) {
            control.wake.lock().take();
        }
    });
}

/// Entrypoint #3: detach replies/portable handles and interrupt projections for `runtime_id`.
pub extern "C" fn fence_worker(runtime_id: u32) {
    bun_ffi_guard((), || {
        if let Some(control) = active_control(runtime_id) {
            if let Some(managed) = control.managed.upgrade() {
                managed.reply.lock().take();
                let detached = managed.portable.lock().detach();
                drop(detached);
            }
            if let Some(projections) = control.projections.upgrade() {
                projections.interrupt();
            }
        }
    });
}

thread_local! {
    static MANAGED: RefCell<Weak<ManagedBridge>> = const { RefCell::new(Weak::new()) };
}

/// Entrypoint #4: bind the calling OS thread as the Worker for `runtime_id`.
pub extern "C" fn register(runtime_id: u32) -> i32 {
    bun_ffi_guard(-1, || {
        let Some(id) = NonZeroU32::new(runtime_id) else {
            return -1;
        };
        let Some((projections, managed)) = RUNTIMES
            .lock()
            .get_mut(&id)
            .and_then(|slot| slot.bootstrap.take())
        else {
            return -1;
        };
        let Some(table) = projections.upgrade() else {
            return -1;
        };
        if table.bind_current_worker().is_err() {
            return -1;
        }
        MANAGED.with(|slot| *slot.borrow_mut() = managed);
        0
    })
}

pub use cordis_js_wire::BunPackageDependencies;

/// Entrypoint #5: publish a package inspection/resolution JSON reply from the Worker.
///
/// # Safety
///
/// If `data` is non-null, it must point to a NUL-terminated UTF-8 JSON buffer
/// within `16 MiB + 1` readable bytes.
pub unsafe extern "C" fn publish_package_reply(data: *const c_char) -> i32 {
    bun_ffi_guard(0, || {
        // SAFETY: Caller contract upholds bounded readability of `data`.
        let Some(reply) =
            (unsafe { decode_ffi_json::<serde_json::Value>(data, MAX_SERVICE_JSON_BYTES) })
        else {
            return 0;
        };
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return 0;
            };
            *bridge.package_reply.lock() = Some(reply);
            1
        })
    })
}

/// Entrypoint #6: configure the Worker's managed Loader reply callback.
pub extern "C" fn configure_managed_reply(reply: Option<ManagedReply>) -> i32 {
    bun_ffi_guard(0, || {
        let Some(reply) = reply else {
            return 0;
        };
        MANAGED.with(|slot| match slot.borrow().upgrade() {
            Some(bridge) => {
                *bridge.reply.lock() = Some(reply);
                1
            }
            None => 0,
        })
    })
}

/// Entrypoint #7: detach the Worker's managed Loader reply callback.
pub extern "C" fn detach_managed_reply() {
    bun_ffi_guard((), || {
        MANAGED.with(|slot| {
            if let Some(bridge) = slot.borrow().upgrade() {
                bridge.reply.lock().take();
            }
        });
    });
}

/// Entrypoint #8: admit an asynchronous managed Loader configuration update.
///
/// # Safety
///
/// If `data` is non-null, it must point to a NUL-terminated UTF-8 JSON buffer
/// within `16 MiB + 1` readable bytes.
pub unsafe extern "C" fn update_managed(request: i32, data: *const c_char) -> i32 {
    bun_ffi_guard(0, || {
        let Some(request_id) = positive_ffi_u32(request) else {
            return 0;
        };
        // SAFETY: Caller contract upholds bounded readability of `data`.
        let Some((id, config)) = (unsafe {
            decode_ffi_json::<(String, serde_json::Value)>(data, MAX_SERVICE_JSON_BYTES)
        }) else {
            return 0;
        };
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return 0;
            };
            let Some((load, catalog, entry_id, mut declaration)) =
                bridge.authority.lock().as_ref().and_then(|authority| {
                    let (entry, declaration) = authority.ids.get(&id)?;
                    Some((
                        authority.load.clone(),
                        authority.catalog.clone(),
                        entry.clone(),
                        declaration.clone(),
                    ))
                })
            else {
                return 0;
            };
            declaration.config = config;
            let raw_request = request_id.get() as i32;
            cordis_core::__internal::detach_completion(async move {
                let outcome = match load.entry(&entry_id) {
                    Some(entry) => entry
                        .update(declaration, catalog.as_ref())
                        .await
                        .map(|_| ()),
                    None => {
                        let reply = *bridge.reply.lock();
                        if let Some(reply) = reply {
                            reply(raw_request, 0);
                        }
                        return;
                    }
                };
                if let Err(error) = &outcome {
                    eprintln!("Bun managed configuration update failed: {error}");
                }
                let reply = *bridge.reply.lock();
                if let Some(reply) = reply {
                    reply(raw_request, i32::from(outcome.is_ok()));
                }
            });
            1
        })
    })
}

fn portable_json_try(value: impl serde::Serialize) -> Option<*mut c_char> {
    serde_json::to_vec(&value)
        .ok()
        .and_then(|bytes| CString::new(bytes).ok())
        .map(CString::into_raw)
}

fn portable_json(value: impl serde::Serialize) -> *mut c_char {
    portable_json_try(value)
        .unwrap_or_else(|| CString::from(PORTABLE_SERIALIZE_FALLBACK_JSON).into_raw())
}

fn publish_portable_reply(bridge: &ManagedBridge, request: u32, result: Option<BunPortableReply>) {
    let staged = bridge.portable.lock().stage_reply(request, result);
    if let Some((reply, raw_request)) = staged {
        reply(raw_request);
    }
}

/// Entrypoint #9: configure the Worker's portable invocation reply callback.
pub extern "C" fn configure_portable_reply(reply: Option<PortableReply>) {
    bun_ffi_guard((), || {
        let Some(reply) = reply else {
            return;
        };
        MANAGED.with(|slot| {
            if let Some(bridge) = slot.borrow().upgrade() {
                bridge.portable.lock().reply = Some(reply);
            }
        });
    });
}

/// Entrypoint #10: detach the Worker's portable invocation reply callback and drain tables.
pub extern "C" fn detach_portable_reply() {
    bun_ffi_guard((), || {
        MANAGED.with(|slot| {
            if let Some(bridge) = slot.borrow().upgrade() {
                let detached = bridge.portable.lock().detach();
                drop(detached);
            }
        });
    });
}

/// Entrypoint #11: consume a staged JSON portable reply for `request`.
pub extern "C" fn take_portable_reply(request: i32) -> *mut c_char {
    bun_ffi_guard(std::ptr::null_mut(), || {
        let Some(request_id) = positive_ffi_u32(request) else {
            return std::ptr::null_mut();
        };
        MANAGED.with(|slot| {
            slot.borrow()
                .upgrade()
                .and_then(|bridge| bridge.portable.lock().replies.remove(&request_id.get()))
                .map_or(std::ptr::null_mut(), portable_json)
        })
    })
}

/// Entrypoint #12: retire all portable references, events, waterfalls, and capabilities
/// owned by `instance` in `O(k)` via `InstancePortableHandles`.
pub extern "C" fn retire_portable_references(instance: i32) {
    bun_ffi_guard((), || {
        let Some(instance_id) = positive_ffi_u32(instance) else {
            return;
        };
        MANAGED.with(|slot| {
            if let Some(bridge) = slot.borrow().upgrade() {
                let retired = bridge.portable.lock().retire_instance(instance_id.get());
                drop(retired);
            }
        });
    });
}

/// Entrypoint #13: configure the unsigned `(op: u8, id: u32)` provider wake callback.
pub extern "C" fn configure_portable_provider(wake: Option<ProviderWake>) {
    bun_ffi_guard((), || {
        let Some(wake) = wake else {
            return;
        };
        MANAGED.with(|slot| {
            if let Some(bridge) = slot.borrow().upgrade() {
                bridge.portable.lock().provider_wake = Some(wake);
            }
        });
    });
}

/// Entrypoint #14: publish a portable Service provider on `instance`.
///
/// # Safety
///
/// If `data` is non-null, it must point to a NUL-terminated UTF-8 JSON buffer
/// within `16 MiB + 1` readable bytes.
pub unsafe extern "C" fn provide_portable(
    instance: i32,
    provider: i32,
    data: *const c_char,
) -> *mut c_char {
    bun_ffi_guard(std::ptr::null_mut(), || {
        let (Some(instance_id), Some(provider_id)) =
            (positive_ffi_u32(instance), positive_ffi_u32(provider))
        else {
            return std::ptr::null_mut();
        };
        // SAFETY: Caller contract upholds bounded readability of `data`.
        let Some((service, contract)) = (unsafe {
            decode_ffi_json::<PortableContractProjection>(data, MAX_SERVICE_JSON_BYTES)
        })
        .and_then(|desc| desc.into_core().ok()) else {
            return std::ptr::null_mut();
        };
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return std::ptr::null_mut();
            };
            let Some(context) = bridge
                .projections
                .upgrade()
                .and_then(|table| table.context(instance).ok())
            else {
                return std::ptr::null_mut();
            };
            let endpoint = Arc::new(BunPortableEndpoint {
                bridge: Arc::downgrade(&bridge),
                instance: instance_id.get(),
                provider: provider_id.get(),
            });
            portable_json(
                match context.provide_portable(service, contract, endpoint) {
                    Ok(_) => PortableProvideProjection::Ok,
                    Err(error) => PortableProvideProjection::Error {
                        error: error.into(),
                    },
                },
            )
        })
    })
}

/// Entrypoint #15: claim the request payload and optional capabilities for provider call `id`.
pub extern "C" fn take_portable_provider_call(id: i32) -> *mut c_char {
    bun_ffi_guard(std::ptr::null_mut(), || {
        let Some(call_id) = positive_ffi_u32(id) else {
            return std::ptr::null_mut();
        };
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return std::ptr::null_mut();
            };
            let mut portable = bridge.portable.lock();
            let Some(call) = portable.provider_calls.get_mut(&call_id.get()) else {
                return std::ptr::null_mut();
            };
            let Some(request) = call.request.take() else {
                return std::ptr::null_mut();
            };
            let (instance, provider, has_next, claims) = (
                call.instance,
                call.provider,
                call.next.is_some(),
                call.claims.take(),
            );
            let claims = if let Some(claims) = claims {
                if bridge
                    .projections
                    .upgrade()
                    .and_then(|table| table.context(instance as i32).ok())
                    .is_none()
                {
                    let removed = portable.remove_provider_call(call_id.get());
                    drop(portable);
                    if let Some(removed) = removed {
                        let _ = removed.outcome.send(Err(unavailable_provider().into()));
                    }
                    return std::ptr::null_mut();
                }
                Some(claims.install(instance, &mut portable))
            } else {
                None
            };
            if let Some(raw) =
                portable_json_try((provider as i32, request, has_next, instance as i32, claims))
            {
                raw
            } else {
                let removed = portable.remove_provider_call(call_id.get());
                drop(portable);
                if let Some(removed) = removed {
                    let _ = removed.outcome.send(Err(PortableServiceFailure {
                        code: "portable/js-provider-invalid-packet".into(),
                        message: "Bun provider call payload could not be framed".into(),
                        receipt: None,
                        status: Some(PortableFailureStatus::InvalidArg),
                    }
                    .into()));
                }
                std::ptr::null_mut()
            }
        })
    })
}

enum DecodedProviderOutcome {
    Parsed(BunPortableProviderOutcome),
    Rejected {
        status: PortableFailureStatus,
        code: &'static str,
        message: &'static str,
    },
}

unsafe fn decode_provider_outcome(ptr: *const c_char) -> DecodedProviderOutcome {
    // SAFETY: Caller contract upholds bounded readability of `ptr`.
    let bytes = match unsafe { bounded_cstr_bytes(ptr, MAX_SERVICE_JSON_BYTES) } {
        Ok(bytes) => bytes,
        Err(BoundedCStrError::Null) => {
            return DecodedProviderOutcome::Rejected {
                status: PortableFailureStatus::InvalidArg,
                code: "portable/js-provider-invalid-outcome",
                message: "Bun provider returned a null outcome pointer",
            };
        }
        Err(BoundedCStrError::MissingNulOrTooLong { .. }) => {
            return DecodedProviderOutcome::Rejected {
                status: PortableFailureStatus::QuotaExceeded,
                code: "portable/js-provider-quota-exceeded",
                message: "Bun provider outcome exceeded 16 MiB or lacked NUL terminator",
            };
        }
    };
    if BoundaryLimits::validate_json_nesting_depth(bytes, BoundaryLimits::DEFAULT.max_nesting_depth)
        .is_err()
    {
        return DecodedProviderOutcome::Rejected {
            status: PortableFailureStatus::QuotaExceeded,
            code: "portable/js-provider-quota-exceeded",
            message: "Bun provider outcome JSON nesting depth exceeds limit 64",
        };
    }
    match serde_json::from_slice::<BunPortableProviderOutcome>(bytes) {
        Ok(parsed) => DecodedProviderOutcome::Parsed(parsed),
        Err(_) => DecodedProviderOutcome::Rejected {
            status: PortableFailureStatus::InvalidArg,
            code: "portable/js-provider-invalid-outcome",
            message: "Bun provider returned an invalid portable outcome",
        },
    }
}

/// Entrypoint #16: complete provider call `id` with its JSON-encoded outcome.
///
/// # Safety
///
/// If `outcome` is non-null, it must point to a NUL-terminated UTF-8 JSON buffer
/// within `16 MiB + 1` readable bytes.
pub unsafe extern "C" fn finish_portable_provider_call(id: i32, outcome: *const c_char) {
    bun_ffi_guard((), || {
        let Some(call_id) = positive_ffi_u32(id) else {
            return;
        };
        // SAFETY: Caller contract upholds bounded readability of `outcome`.
        let decoded = unsafe { decode_provider_outcome(outcome) };
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return;
            };
            let mut portable = bridge.portable.lock();
            let Some(mut call) = portable.provider_calls.remove(&call_id.get()) else {
                return;
            };
            portable.detach_instance_provider_call(call.instance, call_id.get());
            let result = match decoded {
                DecodedProviderOutcome::Parsed(BunPortableProviderOutcome::Ok { packet }) => {
                    ValuePacket::try_from(packet)
                        .ok()
                        .map(|packet| Ok(Some(packet)))
                }
                DecodedProviderOutcome::Parsed(BunPortableProviderOutcome::Error {
                    code,
                    message,
                    receipt,
                }) => receipt
                    .map(TryInto::try_into)
                    .transpose()
                    .ok()
                    .map(|receipt| {
                        Err(PortableServiceFailure {
                            code,
                            message,
                            receipt,
                            status: None,
                        }
                        .into())
                    }),
                DecodedProviderOutcome::Parsed(BunPortableProviderOutcome::Next { receipt }) => {
                    if portable
                        .next_failures
                        .get(&receipt)
                        .is_some_and(|(owner, _)| *owner == call_id.get())
                    {
                        portable
                            .next_failures
                            .remove(&receipt)
                            .map(|(_, failure)| Err(CallbackFailure::Invocation(failure)))
                    } else {
                        None
                    }
                }
                DecodedProviderOutcome::Parsed(BunPortableProviderOutcome::Panic {
                    diagnostic,
                }) => Some(Err(CallbackFailure::Panic(diagnostic))),
                DecodedProviderOutcome::Parsed(BunPortableProviderOutcome::Miss) => Some(Ok(None)),
                DecodedProviderOutcome::Rejected {
                    status,
                    code,
                    message,
                } => Some(Err(PortableServiceFailure {
                    code: code.into(),
                    message: message.into(),
                    receipt: None,
                    status: Some(status),
                }
                .into())),
            }
            .unwrap_or_else(|| {
                Err(PortableServiceFailure {
                    code: "portable/js-provider-invalid-outcome".into(),
                    message: "Bun provider returned an invalid portable outcome".into(),
                    receipt: None,
                    status: Some(PortableFailureStatus::InvalidArg),
                }
                .into())
            });
            for receipt in call.next_receipts.drain(..) {
                portable.next_failures.remove(&receipt);
            }
            drop(portable);
            let _ = call.outcome.send(result);
        });
    });
}

/// Entrypoint #17: resolve a portable Service reference on `instance`.
///
/// # Safety
///
/// If `data` is non-null, it must point to a NUL-terminated UTF-8 JSON buffer
/// within `16 MiB + 1` readable bytes.
pub unsafe extern "C" fn resolve_portable(instance: i32, data: *const c_char) -> *mut c_char {
    bun_ffi_guard(std::ptr::null_mut(), || {
        let Some(instance_id) = positive_ffi_u32(instance) else {
            return std::ptr::null_mut();
        };
        // SAFETY: Caller contract upholds bounded readability of `data`.
        let Some((name, contract)) = (unsafe {
            decode_ffi_json::<PortableContractProjection>(data, MAX_SERVICE_JSON_BYTES)
        })
        .and_then(|desc| desc.into_core().ok()) else {
            return std::ptr::null_mut();
        };
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return std::ptr::null_mut();
            };
            let Some(context) = bridge
                .projections
                .upgrade()
                .and_then(|table| table.context(instance).ok())
            else {
                return std::ptr::null_mut();
            };
            if !bridge.portable.lock().ensure_handle_capacity(1) {
                return std::ptr::null_mut();
            }
            match context.try_portable(&name, &contract) {
                Ok(reference) => {
                    let mut portable = bridge.portable.lock();
                    let Some(reference_id) = portable.alloc_nonzero_handle() else {
                        return std::ptr::null_mut();
                    };
                    portable.insert_reference(
                        reference_id.get(),
                        instance_id.get(),
                        Arc::new(reference),
                    );
                    portable_json(PortableResolveProjection::Ok {
                        reference: reference_id.get(),
                    })
                }
                Err(error) => portable_json(PortableResolveProjection::Error {
                    error: error.into(),
                }),
            }
        })
    })
}

/// Entrypoint #18: invoke a resolved portable Service `reference` asynchronously.
///
/// # Safety
///
/// If `data` is non-null, it must point to a NUL-terminated UTF-8 JSON buffer
/// within `16 MiB + 1` readable bytes.
pub unsafe extern "C" fn invoke_portable(request: i32, reference: u32, data: *const c_char) -> i32 {
    bun_ffi_guard(0, || {
        let Some(request_id) = positive_ffi_u32(request) else {
            return 0;
        };
        if reference == 0 {
            return 0;
        }
        // SAFETY: Caller contract upholds bounded readability of `data`.
        let Some(packet) =
            (unsafe { decode_ffi_json::<BunPortablePacket>(data, MAX_SERVICE_JSON_BYTES) })
                .and_then(|packet| ValuePacket::try_from(packet).ok())
        else {
            return 0;
        };
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return 0;
            };
            let Some(reference) = bridge
                .portable
                .lock()
                .references
                .get(&reference)
                .map(|(_, reference)| Arc::clone(reference))
            else {
                return 0;
            };
            cordis_core::__internal::detach_completion(async move {
                let result = match reference.invoke(packet).await {
                    Ok(packet) => BunPortablePacket::try_from(packet)
                        .ok()
                        .map(|packet| BunPortableInvoke::Ok { packet }),
                    Err(error) => {
                        let receipt = match &error {
                            PortableServiceError::Provider(failure) => failure.receipt.clone(),
                            _ => None,
                        };
                        Some(BunPortableInvoke::Error {
                            error: error.into(),
                            receipt: receipt.map(Into::into),
                        })
                    }
                };
                publish_portable_reply(
                    &bridge,
                    request_id.get(),
                    result.map(BunPortableReply::Service),
                );
            });
            1
        })
    })
}

/// Entrypoint #19: register a portable Event listener (`kind` in `0..=3`) on `instance`.
///
/// # Safety
///
/// If `data` is non-null, it must point to a NUL-terminated UTF-8 JSON buffer
/// within `4 MiB + 1` readable bytes.
pub unsafe extern "C" fn register_portable_event(
    instance: i32,
    listener: i32,
    kind: i32,
    data: *const c_char,
) -> *mut c_char {
    bun_ffi_guard(std::ptr::null_mut(), || {
        let (Some(instance_id), Some(listener_id)) =
            (positive_ffi_u32(instance), positive_ffi_u32(listener))
        else {
            return std::ptr::null_mut();
        };
        if !(0..=3).contains(&kind) {
            return std::ptr::null_mut();
        }
        // SAFETY: Caller contract upholds bounded readability of `data`.
        let Some(contract) = (unsafe {
            decode_ffi_json::<PortableEventContractProjection>(data, MAX_EVENT_JSON_BYTES)
        })
        .and_then(|descriptor| descriptor.into_core().ok()) else {
            return std::ptr::null_mut();
        };
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return std::ptr::null_mut();
            };
            let Some(context) = bridge
                .projections
                .upgrade()
                .and_then(|table| table.context(instance).ok())
            else {
                return portable_json(PortableEventRegistrationProjection::Error {
                    error: PortableEventErrorProjection::stale(),
                });
            };
            let endpoint = Arc::new(BunPortableEndpoint {
                bridge: Arc::downgrade(&bridge),
                instance: instance_id.get(),
                provider: listener_id.get(),
            });
            let options = ListenerOptions::default();
            let registration = match kind {
                0 => context.on_portable_query(contract, endpoint, options),
                1 => context.on_portable_observer(contract, endpoint, options),
                2 => context.on_portable_mapper(contract, endpoint, options),
                3 => context.on_portable_around(contract, endpoint, options),
                _ => unreachable!("kind validated to 0..=3"),
            };
            let result = match registration {
                Ok(registration) => {
                    bridge.portable.lock().insert_registration(
                        listener_id.get(),
                        instance_id.get(),
                        registration,
                    );
                    PortableEventRegistrationProjection::Ok {
                        registration: listener_id.get(),
                    }
                }
                Err(error) => {
                    let message = error.to_string();
                    let error = match error {
                        ForeignEventRegistrationError::StaleGeneration
                        | ForeignEventRegistrationError::Registration(
                            ListenerRegistrationError::InactiveContext,
                        ) => PortableEventErrorProjection::stale(),
                        other => {
                            let kind = match other {
                                ForeignEventRegistrationError::Registration(
                                    ListenerRegistrationError::EventContractMismatch { .. },
                                ) => "contractMismatch",
                                _ => "registration",
                            };
                            PortableEventErrorProjection {
                                kind,
                                diagnostic: message.clone(),
                                message,
                                code: None,
                                receipt: None,
                            }
                        }
                    };
                    PortableEventRegistrationProjection::Error { error }
                }
            };
            portable_json(result)
        })
    })
}

/// Entrypoint #20: remove a portable Event listener, returning unsigned [`BunEventRemoveStatus`].
pub extern "C" fn remove_portable_event(instance: i32, listener: i32) -> u8 {
    bun_ffi_guard(BunEventRemoveStatus::StaleRegistration as u8, || {
        let (Some(instance_id), Some(listener_id)) =
            (positive_ffi_u32(instance), positive_ffi_u32(listener))
        else {
            return BunEventRemoveStatus::StaleRegistration as u8;
        };
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return BunEventRemoveStatus::StaleRegistration as u8;
            };
            if bridge
                .projections
                .upgrade()
                .and_then(|table| table.context(instance).ok())
                .is_none()
            {
                return BunEventRemoveStatus::StaleRegistration as u8;
            }
            let registration = {
                let mut portable = bridge.portable.lock();
                let Some((owner, slot)) = portable.registrations.get_mut(&listener_id.get()) else {
                    return BunEventRemoveStatus::StaleRegistration as u8;
                };
                if *owner != instance_id.get() {
                    return BunEventRemoveStatus::StaleRegistration as u8;
                }
                let Some(registration) = slot.take() else {
                    return BunEventRemoveStatus::AlreadyRemoved as u8;
                };
                registration
            };
            if registration.remove() {
                BunEventRemoveStatus::Removed as u8
            } else {
                BunEventRemoveStatus::AlreadyRemoved as u8
            }
        })
    })
}

/// Entrypoint #21: dispatch an unscoped portable Event query from `instance`.
///
/// # Safety
///
/// If `data` is non-null, it must point to a NUL-terminated UTF-8 JSON buffer
/// within `4 MiB + 1` readable bytes.
pub unsafe extern "C" fn query_portable_event(
    request: i32,
    instance: i32,
    data: *const c_char,
) -> i32 {
    bun_ffi_guard(0, || {
        let (Some(request_id), Some(instance_id)) =
            (positive_ffi_u32(request), positive_ffi_u32(instance))
        else {
            return 0;
        };
        // SAFETY: Caller contract upholds bounded readability of `data`.
        let Some((contract, packet)) = (unsafe {
            decode_ffi_json::<(PortableEventContractProjection, BunPortablePacket)>(
                data,
                MAX_EVENT_JSON_BYTES,
            )
        })
        .and_then(|(descriptor, packet)| {
            Some((
                descriptor.into_core().ok()?,
                ValuePacket::try_from(packet).ok()?,
            ))
        }) else {
            return 0;
        };
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return 0;
            };
            let context = bridge
                .projections
                .upgrade()
                .and_then(|table| table.context(instance).ok());
            cordis_core::__internal::detach_completion(async move {
                let result = match &context {
                    Some(context) => {
                        context
                            .query_portable(contract, Routing::Unscoped, packet)
                            .await
                    }
                    None => Err(PortableEventDispatchError::StaleGeneration),
                };
                let staged = {
                    let mut portable = bridge.portable.lock();
                    let result = match result {
                        Ok(QueryOutcome::Miss) => Some(BunPortableEventQuery::Miss),
                        Ok(QueryOutcome::Answer(packet)) => BunPortablePacket::try_from(packet)
                            .ok()
                            .map(|packet| BunPortableEventQuery::Answer { packet }),
                        Err(error) => {
                            let registration = match &error {
                                PortableEventDispatchError::Dispatch(
                                    DispatchError::Invocation(failure),
                                ) => failure.registration_id().cloned(),
                                _ => None,
                            };
                            let live = context.is_some_and(|context| context.validate().is_ok());
                            Some(BunPortableEventQuery::Error {
                                error: portable.event_failure(
                                    request_id.get(),
                                    instance_id.get(),
                                    live,
                                    error.into(),
                                    registration,
                                ),
                            })
                        }
                    };
                    portable.stage_reply(request_id.get(), result.map(BunPortableReply::Event))
                };
                if let Some((reply, raw_request)) = staged {
                    reply(raw_request);
                }
            });
            1
        })
    })
}

impl PortableConsumer {
    #[must_use]
    fn detach(&mut self) -> RetiredInstanceItems {
        self.reply.take();
        self.provider_wake.take();
        self.by_instance.clear();
        self.replies.clear();
        self.provider_retirements.clear();
        self.next_failures.clear();
        RetiredInstanceItems {
            references: self.references.drain().map(|(_, (_, r))| r).collect(),
            provider_calls: self.provider_calls.drain().map(|(_, c)| c).collect(),
            registrations: self.registrations.drain().map(|(_, (_, r))| r).collect(),
            waterfalls: self.waterfalls.drain().map(|(_, (_, w))| w).collect(),
            event_failure_receipts: self
                .event_failure_receipts
                .drain()
                .map(|(_, (_, r))| r)
                .collect(),
            capability_owners: self
                .capability_owners
                .drain()
                .map(|(_, (_, o))| o)
                .collect(),
            capability_refs: self.capability_refs.drain().map(|(_, (_, r))| r).collect(),
            stream_senders: self.stream_senders.drain().map(|(_, s)| s).collect(),
            stream_receivers: self.stream_receivers.drain().map(|(_, r)| r).collect(),
        }
    }

    #[must_use]
    fn retire_instance(&mut self, instance: u32) -> RetiredInstanceItems {
        let Some(owned) = self.by_instance.remove(&instance) else {
            return RetiredInstanceItems::default();
        };
        let mut retired = RetiredInstanceItems::default();
        for handle in owned.references {
            if let Some((_, reference)) = self.references.remove(&handle) {
                retired.references.push(reference);
            }
        }
        for id in owned.provider_calls {
            if let Some(call) = self.provider_calls.remove(&id) {
                for receipt in &call.next_receipts {
                    self.next_failures.remove(receipt);
                }
                retired.provider_calls.push(call);
            }
        }
        for listener in owned.registrations {
            if let Some((_, registration)) = self.registrations.remove(&listener) {
                retired.registrations.push(registration);
            }
        }
        for suspension in owned.waterfalls {
            if let Some((_, tail)) = self.waterfalls.remove(&suspension) {
                retired.waterfalls.push(tail);
            }
        }
        for receipt in owned.event_failure_receipts {
            if let Some((_, reg_id)) = self.event_failure_receipts.remove(&receipt) {
                retired.event_failure_receipts.push(reg_id);
            }
        }
        for handle in owned.capability_owners {
            if let Some((_, owner)) = self.capability_owners.remove(&handle) {
                retired.capability_owners.push(owner);
            }
        }
        for handle in owned.capability_refs {
            if let Some((_, reference)) = self.capability_refs.remove(&handle) {
                retired.capability_refs.push(reference);
            }
        }
        for handle in owned.stream_senders {
            if let Some(half) = self.stream_senders.remove(&handle) {
                retired.stream_senders.push(half);
            }
        }
        for handle in owned.stream_receivers {
            if let Some(half) = self.stream_receivers.remove(&handle) {
                retired.stream_receivers.push(half);
            }
        }
        retired
    }

    fn prune_instance_if_empty(&mut self, instance: u32) {
        if self
            .by_instance
            .get(&instance)
            .is_some_and(InstancePortableHandles::is_empty)
        {
            self.by_instance.remove(&instance);
        }
    }

    fn insert_reference(&mut self, handle: u32, instance: u32, reference: Arc<PortableServiceRef>) {
        self.references.insert(handle, (instance, reference));
        self.by_instance
            .entry(instance)
            .or_default()
            .references
            .insert(handle);
    }

    fn insert_provider_call(&mut self, id: u32, call: ProviderCall) {
        let instance = call.instance;
        self.provider_calls.insert(id, call);
        self.by_instance
            .entry(instance)
            .or_default()
            .provider_calls
            .insert(id);
    }

    fn detach_instance_provider_call(&mut self, instance: u32, id: u32) {
        if let Some(handles) = self.by_instance.get_mut(&instance) {
            handles.provider_calls.remove(&id);
            self.prune_instance_if_empty(instance);
        }
    }

    fn remove_provider_call(&mut self, id: u32) -> Option<ProviderCall> {
        let call = self.provider_calls.remove(&id)?;
        self.detach_instance_provider_call(call.instance, id);
        for receipt in &call.next_receipts {
            self.next_failures.remove(receipt);
        }
        Some(call)
    }

    fn insert_registration(
        &mut self,
        listener: u32,
        instance: u32,
        registration: ListenerRegistration,
    ) {
        self.registrations
            .insert(listener, (instance, Some(registration)));
        self.by_instance
            .entry(instance)
            .or_default()
            .registrations
            .insert(listener);
    }

    fn insert_waterfall(
        &mut self,
        suspension: u32,
        instance: u32,
        tail: ForeignPortableWaterfallTail,
    ) {
        self.waterfalls.insert(suspension, (instance, tail));
        self.by_instance
            .entry(instance)
            .or_default()
            .waterfalls
            .insert(suspension);
    }

    fn remove_waterfall(&mut self, suspension: u32) -> Option<(u32, ForeignPortableWaterfallTail)> {
        let (instance, tail) = self.waterfalls.remove(&suspension)?;
        if let Some(handles) = self.by_instance.get_mut(&instance) {
            handles.waterfalls.remove(&suspension);
            self.prune_instance_if_empty(instance);
        }
        Some((instance, tail))
    }

    fn insert_event_failure_receipt(
        &mut self,
        receipt: u32,
        instance: u32,
        registration: ListenerRegistrationId,
    ) {
        self.event_failure_receipts
            .insert(receipt, (instance, registration));
        self.by_instance
            .entry(instance)
            .or_default()
            .event_failure_receipts
            .insert(receipt);
    }

    fn remove_event_failure_receipt(
        &mut self,
        receipt: u32,
    ) -> Option<(u32, ListenerRegistrationId)> {
        let (instance, reg_id) = self.event_failure_receipts.remove(&receipt)?;
        if let Some(handles) = self.by_instance.get_mut(&instance) {
            handles.event_failure_receipts.remove(&receipt);
            self.prune_instance_if_empty(instance);
        }
        Some((instance, reg_id))
    }

    pub(super) fn insert_capability_owner(
        &mut self,
        handle: u32,
        instance: u32,
        owned: PortableCapabilityOwned,
    ) {
        self.capability_owners.insert(handle, (instance, owned));
        self.by_instance
            .entry(instance)
            .or_default()
            .capability_owners
            .insert(handle);
    }

    pub(super) fn remove_capability_owner(
        &mut self,
        handle: u32,
    ) -> Option<(u32, PortableCapabilityOwned)> {
        let (instance, owned) = self.capability_owners.remove(&handle)?;
        if let Some(handles) = self.by_instance.get_mut(&instance) {
            handles.capability_owners.remove(&handle);
            self.prune_instance_if_empty(instance);
        }
        Some((instance, owned))
    }

    pub(super) fn insert_capability_ref(
        &mut self,
        handle: u32,
        instance: u32,
        reference: Arc<PortableCapabilityRef>,
    ) {
        self.capability_refs.insert(handle, (instance, reference));
        self.by_instance
            .entry(instance)
            .or_default()
            .capability_refs
            .insert(handle);
    }

    pub(super) fn remove_capability_ref(
        &mut self,
        handle: u32,
    ) -> Option<(u32, Arc<PortableCapabilityRef>)> {
        let (instance, reference) = self.capability_refs.remove(&handle)?;
        if let Some(handles) = self.by_instance.get_mut(&instance) {
            handles.capability_refs.remove(&handle);
            self.prune_instance_if_empty(instance);
        }
        Some((instance, reference))
    }

    pub(super) fn insert_stream_sender(
        &mut self,
        handle: u32,
        half: BunStreamHalf<PortableStreamSender>,
    ) {
        let instance = half.owner;
        self.stream_senders.insert(handle, half);
        self.by_instance
            .entry(instance)
            .or_default()
            .stream_senders
            .insert(handle);
    }

    pub(super) fn remove_stream_sender(
        &mut self,
        handle: u32,
    ) -> Option<BunStreamHalf<PortableStreamSender>> {
        let half = self.stream_senders.remove(&handle)?;
        if let Some(handles) = self.by_instance.get_mut(&half.owner) {
            handles.stream_senders.remove(&handle);
            self.prune_instance_if_empty(half.owner);
        }
        Some(half)
    }

    pub(super) fn insert_stream_receiver(
        &mut self,
        handle: u32,
        half: BunStreamHalf<BunStreamReceiver>,
    ) {
        let instance = half.owner;
        self.stream_receivers.insert(handle, half);
        self.by_instance
            .entry(instance)
            .or_default()
            .stream_receivers
            .insert(handle);
    }

    pub(super) fn remove_stream_receiver(
        &mut self,
        handle: u32,
    ) -> Option<BunStreamHalf<BunStreamReceiver>> {
        let half = self.stream_receivers.remove(&handle)?;
        if let Some(handles) = self.by_instance.get_mut(&half.owner) {
            handles.stream_receivers.remove(&handle);
            self.prune_instance_if_empty(half.owner);
        }
        Some(half)
    }

    fn ensure_handle_capacity(&self, count: u32) -> bool {
        self.next.checked_add(count).is_some()
    }

    fn alloc_nonzero_handle(&mut self) -> Option<NonZeroU32> {
        let next = self.next.checked_add(1)?;
        self.next = next;
        NonZeroU32::new(next)
    }

    fn event_failure(
        &mut self,
        request: u32,
        instance: u32,
        live: bool,
        mut error: PortableEventErrorProjection,
        registration: Option<ListenerRegistrationId>,
    ) -> PortableEventErrorProjection {
        if self.reply.is_some()
            && live
            && let Some(registration) = registration
        {
            self.insert_event_failure_receipt(request, instance, registration);
            error.receipt = Some(request);
        }
        error
    }

    fn waterfall_failure(
        &mut self,
        request: u32,
        instance: u32,
        live: bool,
        error: PortableWaterfallSuspensionError,
    ) -> BunPortableWaterfall {
        let registration = match &error {
            PortableWaterfallSuspensionError::Dispatch(DispatchError::Invocation(failure)) => {
                failure.registration_id().cloned()
            }
            _ => None,
        };
        BunPortableWaterfall::Error {
            error: self.event_failure(request, instance, live, error.into(), registration),
        }
    }

    fn stage_reply(
        &mut self,
        request: u32,
        result: Option<BunPortableReply>,
    ) -> Option<(PortableReply, i32)> {
        let reply = self.reply?;
        if let Some(result) = result {
            self.replies.insert(request, result);
        }
        Some((reply, request as i32))
    }
}

/// Entrypoint #22: start a suspendable portable Event waterfall on `instance`.
///
/// # Safety
///
/// If `data` is non-null, it must point to a NUL-terminated UTF-8 JSON buffer
/// within `4 MiB + 1` readable bytes.
pub unsafe extern "C" fn start_portable_waterfall(
    request: i32,
    instance: i32,
    data: *const c_char,
) -> i32 {
    bun_ffi_guard(0, || {
        let (Some(request_id), Some(instance_id)) =
            (positive_ffi_u32(request), positive_ffi_u32(instance))
        else {
            return 0;
        };
        // SAFETY: Caller contract upholds bounded readability of `data`.
        let Some((contract, packet)) = (unsafe {
            decode_ffi_json::<(PortableEventContractProjection, BunPortablePacket)>(
                data,
                MAX_EVENT_JSON_BYTES,
            )
        })
        .and_then(|(descriptor, packet)| {
            Some((
                descriptor.into_core().ok()?,
                ValuePacket::try_from(packet).ok()?,
            ))
        }) else {
            return 0;
        };
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return 0;
            };
            let Some(context) = bridge
                .projections
                .upgrade()
                .and_then(|table| table.context(instance).ok())
            else {
                publish_portable_reply(
                    &bridge,
                    request_id.get(),
                    Some(BunPortableReply::Waterfall(BunPortableWaterfall::Error {
                        error: PortableEventErrorProjection::stale(),
                    })),
                );
                return 1;
            };
            cordis_core::__internal::detach_completion(async move {
                let result =
                    match context.suspend_portable_waterfall(contract, Routing::Unscoped, packet) {
                        Ok(suspension) => suspension.drive().await,
                        Err(error) => Err(error),
                    };
                let staged = {
                    let mut portable = bridge.portable.lock();
                    if portable.reply.is_none() {
                        return;
                    }
                    let result = match result {
                        Ok(ForeignPortableWaterfallProgress::Tail(tail))
                            if context.validate().is_ok() =>
                        {
                            match BunPortablePacket::try_from(tail.args().clone()) {
                                Ok(packet) => {
                                    portable.insert_waterfall(
                                        request_id.get(),
                                        instance_id.get(),
                                        tail,
                                    );
                                    Some(BunPortableWaterfall::Tail {
                                        suspension: request_id.get(),
                                        packet,
                                    })
                                }
                                Err(_) => None,
                            }
                        }
                        Ok(ForeignPortableWaterfallProgress::Complete(packet)) => {
                            BunPortablePacket::try_from(packet)
                                .ok()
                                .map(|packet| BunPortableWaterfall::Complete { packet })
                        }
                        Ok(_) => Some(BunPortableWaterfall::Error {
                            error: PortableEventErrorProjection::stale(),
                        }),
                        Err(error) => Some(portable.waterfall_failure(
                            request_id.get(),
                            instance_id.get(),
                            context.validate().is_ok(),
                            error,
                        )),
                    };
                    portable.stage_reply(request_id.get(), result.map(BunPortableReply::Waterfall))
                };
                if let Some((reply, raw_request)) = staged {
                    reply(raw_request);
                }
            });
            1
        })
    })
}

enum PreparedWaterfallTailOutcome {
    Ok(BunPortablePacket),
    Error { code: String, message: String },
    Next(InvocationFailure),
    Panic(String),
}

/// Entrypoint #23: resume a suspended portable Event waterfall tail.
///
/// # Safety
///
/// If `data` is non-null, it must point to a NUL-terminated UTF-8 JSON buffer
/// within `4 MiB + 1` readable bytes.
pub unsafe extern "C" fn resume_portable_waterfall(
    request: i32,
    suspension: i32,
    data: *const c_char,
) -> i32 {
    bun_ffi_guard(0, || {
        let (Some(request_id), Some(suspension_id)) =
            (positive_ffi_u32(request), positive_ffi_u32(suspension))
        else {
            return 0;
        };
        // SAFETY: Caller contract upholds bounded readability of `data`.
        let Some(outcome) =
            (unsafe { decode_ffi_json::<BunWaterfallTailOutcome>(data, MAX_EVENT_JSON_BYTES) })
        else {
            return 0;
        };
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return 0;
            };
            let (instance, tail, prepared) = {
                let mut portable = bridge.portable.lock();
                if !portable.waterfalls.contains_key(&suspension_id.get()) {
                    let message =
                        "portable waterfall suspension is stale or already resumed".to_owned();
                    let staged = portable.stage_reply(
                        request_id.get(),
                        Some(BunPortableReply::Waterfall(BunPortableWaterfall::Error {
                            error: PortableEventErrorProjection {
                                kind: "adapter",
                                diagnostic: message.clone(),
                                message,
                                code: Some("portable/already-used".into()),
                                receipt: None,
                            },
                        })),
                    );
                    drop(portable);
                    if let Some((reply, raw_request)) = staged {
                        reply(raw_request);
                    }
                    return 1;
                }
                let prepared = match outcome {
                    BunWaterfallTailOutcome::Ok { packet } => {
                        PreparedWaterfallTailOutcome::Ok(packet)
                    }
                    BunWaterfallTailOutcome::Error { code, message } => {
                        PreparedWaterfallTailOutcome::Error { code, message }
                    }
                    BunWaterfallTailOutcome::Panic { diagnostic } => {
                        PreparedWaterfallTailOutcome::Panic(diagnostic)
                    }
                    BunWaterfallTailOutcome::Next { receipt } => {
                        // Validate that `receipt` belongs to a still-live `Around`
                        // `ProviderCall` (when an outer JS `around` callback invokes
                        // `next()` inside an inner `waterfall` tail per `host.js`) and
                        // prune `next_receipts` BEFORE removing `suspension`.
                        if receipt == 0 {
                            return 0;
                        }
                        let Some((owner_call_id, _)) = portable.next_failures.get(&receipt) else {
                            return 0;
                        };
                        let owner_call_id = *owner_call_id;
                        if !portable.provider_calls.contains_key(&owner_call_id) {
                            portable.next_failures.remove(&receipt);
                            return 0;
                        }
                        let (_, failure) = portable
                            .next_failures
                            .remove(&receipt)
                            .expect("receipt verified under lock");
                        if let Some(owner_call) = portable.provider_calls.get_mut(&owner_call_id) {
                            owner_call.next_receipts.retain(|&id| id != receipt);
                        }
                        PreparedWaterfallTailOutcome::Next(failure)
                    }
                };
                let (instance, tail) = portable
                    .remove_waterfall(suspension_id.get())
                    .expect("suspension checked under lock");
                (instance, tail, prepared)
            };
            let context = bridge
                .projections
                .upgrade()
                .and_then(|table| table.context(instance as i32).ok());
            cordis_core::__internal::detach_completion(async move {
                let result = match prepared {
                    PreparedWaterfallTailOutcome::Ok(packet) => {
                        match ValuePacket::try_from(packet) {
                            Ok(packet) => tail.resume(Ok(packet)).await,
                            Err(error) => {
                                tail.resume(Err(PortableEventFailure {
                                    code: "portable/js-invalid-tail-packet".into(),
                                    message: error.to_string(),
                                }))
                                .await
                            }
                        }
                    }
                    PreparedWaterfallTailOutcome::Error { code, message } => {
                        tail.resume(Err(PortableEventFailure { code, message }))
                            .await
                    }
                    PreparedWaterfallTailOutcome::Next(failure) => {
                        tail.resume_invocation(failure).await
                    }
                    PreparedWaterfallTailOutcome::Panic(diagnostic) => {
                        tail.resume_panic(diagnostic).await
                    }
                };
                let staged = {
                    let mut portable = bridge.portable.lock();
                    let result = match result {
                        Ok(packet) => BunPortablePacket::try_from(packet)
                            .ok()
                            .map(|packet| BunPortableWaterfall::Complete { packet }),
                        Err(error) => Some(portable.waterfall_failure(
                            request_id.get(),
                            instance,
                            context.is_some_and(|context| context.validate().is_ok()),
                            error,
                        )),
                    };
                    portable.stage_reply(request_id.get(), result.map(BunPortableReply::Waterfall))
                };
                if let Some((reply, raw_request)) = staged {
                    reply(raw_request);
                }
            });
            1
        })
    })
}

/// Entrypoint #24: invoke the downstream `next` continuation inside an `Around` listener call `id`.
///
/// # Safety
///
/// If `data` is non-null, it must point to a NUL-terminated UTF-8 JSON buffer
/// within `4 MiB + 1` readable bytes.
pub unsafe extern "C" fn call_portable_next(request: i32, id: i32, data: *const c_char) -> i32 {
    bun_ffi_guard(0, || {
        let (Some(request_id), Some(call_id)) = (positive_ffi_u32(request), positive_ffi_u32(id))
        else {
            return 0;
        };
        // SAFETY: Caller contract upholds bounded readability of `data`.
        let Some(packet) =
            (unsafe { decode_ffi_json::<BunPortablePacket>(data, MAX_EVENT_JSON_BYTES) })
                .and_then(|packet| ValuePacket::try_from(packet).ok())
        else {
            return 0;
        };
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return 0;
            };
            let next = bridge
                .portable
                .lock()
                .provider_calls
                .get(&call_id.get())
                .and_then(|call| call.next.clone());
            let Some(next) = next else { return 0 };
            cordis_core::__internal::detach_completion(async move {
                let result = next.call(packet).await;
                let staged = {
                    let mut portable = bridge.portable.lock();
                    let reply = match result {
                        Ok(packet) => BunPortablePacket::try_from(packet)
                            .ok()
                            .map(|packet| BunPortableNext::Ok { packet }),
                        Err(error) => {
                            let mut message = error.to_string();
                            let mut diagnostic = message.clone();
                            let mut code = None;
                            let mut receipt = None;
                            let kind = match error {
                                PortableNextError::AlreadyUsed => "nextAlreadyUsed",
                                PortableNextError::InvalidPacket(_) => "invalidPacket",
                                PortableNextError::Invocation(failure) => {
                                    diagnostic = failure.diagnostic().into();
                                    let kind = if let Some(domain) = failure.portable_failure() {
                                        message = domain.message.clone();
                                        code = Some(domain.code.clone());
                                        "listenerDomain"
                                    } else {
                                        "downstreamInvocation"
                                    };
                                    if let Some(call) =
                                        portable.provider_calls.get_mut(&call_id.get())
                                    {
                                        call.next_receipts.push(request_id.get());
                                        portable
                                            .next_failures
                                            .insert(request_id.get(), (call_id.get(), failure));
                                        receipt = Some(request_id.get());
                                    }
                                    kind
                                }
                                _ => "next",
                            };
                            Some(BunPortableNext::Error {
                                error: PortableEventErrorProjection {
                                    kind,
                                    message,
                                    diagnostic,
                                    code,
                                    receipt: None,
                                },
                                receipt,
                            })
                        }
                    };
                    portable.stage_reply(request_id.get(), reply.map(BunPortableReply::Next))
                };
                if let Some((reply, raw_request)) = staged {
                    reply(raw_request);
                }
            });
            1
        })
    })
}

/// Entrypoint #25: consume an Event listener failure receipt owned by `instance`.
pub extern "C" fn consume_event_failure_receipt(instance: i32, receipt: u32) -> i32 {
    bun_ffi_guard(0, || {
        let Some(instance_id) = positive_ffi_u32(instance) else {
            return 0;
        };
        if receipt == 0 {
            return 0;
        }
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return 0;
            };
            if bridge
                .projections
                .upgrade()
                .and_then(|table| table.context(instance).ok())
                .is_none()
            {
                return 0;
            }
            let mut portable = bridge.portable.lock();
            if !portable
                .event_failure_receipts
                .get(&receipt)
                .is_some_and(|(owner, _)| *owner == instance_id.get())
            {
                return 0;
            }
            i32::from(portable.remove_event_failure_receipt(receipt).is_some())
        })
    })
}

fn retire_capability_provider(
    bridge: Weak<ManagedBridge>,
    provider: u32,
) -> PortableCapabilityCleanup {
    PortableCapabilityCleanup::new(move || async move {
        if let Some(bridge) = bridge.upgrade() {
            let (wake, acknowledgement) = {
                let mut portable = bridge.portable.lock();
                match portable.provider_wake {
                    Some(wake) => {
                        let (ack, receipt) = tokio::sync::oneshot::channel();
                        portable.provider_retirements.insert(provider, ack);
                        (Some(wake), Some(receipt))
                    }
                    None => (None, None),
                }
            };
            if let Some(wake) = wake {
                wake(PROVIDER_WAKE_RETIRE, provider);
            }
            if let Some(acknowledgement) = acknowledgement {
                // The interrupt fence withdraws this waiter before destroying the Worker.
                let _ = acknowledgement.await;
            }
        }
        Ok::<(), std::convert::Infallible>(())
    })
}

/// Entrypoint #26: acknowledge Worker-side cleanup of retired capability `provider`.
pub extern "C" fn acknowledge_provider_retirement(provider: i32) {
    bun_ffi_guard((), || {
        let Some(provider_id) = positive_ffi_u32(provider) else {
            return;
        };
        MANAGED.with(|slot| {
            if let Some(bridge) = slot.borrow().upgrade() {
                let ack = bridge
                    .portable
                    .lock()
                    .provider_retirements
                    .remove(&provider_id.get());
                if let Some(ack) = ack {
                    let _ = ack.send(());
                }
            }
        });
    });
}

/// Entrypoint #27: issue a new owned portable capability on `instance`.
///
/// # Safety
///
/// If `data` is non-null, it must point to a NUL-terminated UTF-8 JSON buffer
/// within `16 MiB + 1` readable bytes.
pub unsafe extern "C" fn issue_capability(
    instance: i32,
    provider: i32,
    data: *const c_char,
) -> *mut c_char {
    bun_ffi_guard(std::ptr::null_mut(), || {
        let (Some(instance_id), Some(provider_id)) =
            (positive_ffi_u32(instance), positive_ffi_u32(provider))
        else {
            return std::ptr::null_mut();
        };
        // SAFETY: Caller contract upholds bounded readability of `data`.
        let Some((_, contract)) = (unsafe {
            decode_ffi_json::<PortableContractProjection>(data, MAX_SERVICE_JSON_BYTES)
        })
        .and_then(|value| value.into_core().ok()) else {
            return std::ptr::null_mut();
        };
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return std::ptr::null_mut();
            };
            let Some(context) = bridge
                .projections
                .upgrade()
                .and_then(|table| table.context(instance).ok())
            else {
                return std::ptr::null_mut();
            };
            if !bridge.portable.lock().ensure_handle_capacity(1) {
                return std::ptr::null_mut();
            }
            let endpoint = Arc::new(BunPortableEndpoint {
                bridge: Arc::downgrade(&bridge),
                instance: instance_id.get(),
                provider: provider_id.get(),
            });
            let cleanup = retire_capability_provider(Arc::downgrade(&bridge), provider_id.get());
            match context.issue_portable_capability_with_cleanup(contract, endpoint, cleanup) {
                Ok(owned) => {
                    let mut portable = bridge.portable.lock();
                    let Some(handle) = portable.alloc_nonzero_handle() else {
                        drop(portable);
                        cordis_core::__internal::detach_completion(async move {
                            let _ = owned.release().await;
                        });
                        return std::ptr::null_mut();
                    };
                    portable.insert_capability_owner(handle.get(), instance_id.get(), owned);
                    portable_json(BunCapabilityHandleProjection::Ok {
                        handle: handle.get(),
                    })
                }
                Err(error) => portable_json(BunCapabilityHandleProjection::Error {
                    error: error.into(),
                }),
            }
        })
    })
}

/// Entrypoint #28: move an owned portable capability handle within `instance`.
///
/// # Safety
///
/// If `data` is non-null, it must point to a NUL-terminated UTF-8 JSON buffer
/// within `16 MiB + 1` readable bytes.
pub unsafe extern "C" fn move_capability(
    instance: i32,
    handle: u32,
    data: *const c_char,
) -> *mut c_char {
    bun_ffi_guard(std::ptr::null_mut(), || {
        let Some(instance_id) = positive_ffi_u32(instance) else {
            return std::ptr::null_mut();
        };
        if handle == 0 {
            return std::ptr::null_mut();
        }
        // SAFETY: Caller contract upholds bounded readability of `data`.
        let Some((contract, packet)) = (unsafe {
            decode_ffi_json::<(PortableContractProjection, BunPortablePacket)>(
                data,
                MAX_SERVICE_JSON_BYTES,
            )
        })
        .and_then(|(descriptor, packet)| {
            Some((
                descriptor.into_core().ok()?.1,
                ValuePacket::try_from(packet).ok()?,
            ))
        }) else {
            return std::ptr::null_mut();
        };
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return std::ptr::null_mut();
            };
            let live = bridge
                .projections
                .upgrade()
                .and_then(|table| table.context(instance).ok())
                .is_some();
            let mut portable = bridge.portable.lock();
            let Some((owner, owned)) = portable.capability_owners.get(&handle) else {
                return std::ptr::null_mut();
            };
            if !live || *owner != instance_id.get() {
                return portable_json(BunCapabilityHandleProjection::Error {
                    error: PortableCapabilityError::StaleGeneration.into(),
                });
            }
            if owned.contract() != &contract {
                return portable_json(BunCapabilityHandleProjection::Error {
                    error: PortableCapabilityError::ContractMismatch.into(),
                });
            }
            if let Err(error) = packet.validate() {
                return portable_json(BunCapabilityHandleProjection::Error {
                    error: PortableCapabilityError::InvalidPacket(error).into(),
                });
            }
            if !portable.ensure_handle_capacity(1) {
                return std::ptr::null_mut();
            }
            let (_, owned) = portable
                .remove_capability_owner(handle)
                .expect("owner held by lock");
            let moved = match owned.into_envelope(packet) {
                Ok(envelope) => match envelope.take_one(&contract) {
                    Ok((_, owned)) => Ok(owned),
                    Err(failure) => {
                        let (error, envelope) = failure.into_parts();
                        let (_, mut claims) = envelope.recover();
                        Err((
                            error,
                            claims.pop().expect("envelope was created from one owner"),
                        ))
                    }
                },
                Err(failure) => Err(failure.into_parts()),
            };
            let result = match moved {
                Ok(owned) => {
                    let replacement = portable
                        .alloc_nonzero_handle()
                        .expect("capacity prechecked under lock");
                    portable.insert_capability_owner(replacement.get(), instance_id.get(), owned);
                    BunCapabilityHandleProjection::Ok {
                        handle: replacement.get(),
                    }
                }
                Err((error, owned)) => {
                    portable.insert_capability_owner(handle, instance_id.get(), owned);
                    BunCapabilityHandleProjection::Error {
                        error: error.into(),
                    }
                }
            };
            portable_json(result)
        })
    })
}

/// Entrypoint #29: borrow a capability reference from `owned` on `instance`.
pub extern "C" fn borrow_capability(instance: i32, owned: u32) -> *mut c_char {
    bun_ffi_guard(std::ptr::null_mut(), || {
        let Some(instance_id) = positive_ffi_u32(instance) else {
            return std::ptr::null_mut();
        };
        if owned == 0 {
            return std::ptr::null_mut();
        }
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return std::ptr::null_mut();
            };
            let Some(context) = bridge
                .projections
                .upgrade()
                .and_then(|table| table.context(instance).ok())
            else {
                return std::ptr::null_mut();
            };
            let mut portable = bridge.portable.lock();
            let Some((owner, capability)) = portable.capability_owners.get(&owned) else {
                return std::ptr::null_mut();
            };
            if *owner != instance_id.get() {
                return std::ptr::null_mut();
            }
            if !portable.ensure_handle_capacity(1) {
                return std::ptr::null_mut();
            }
            let outcome = context.borrow_portable_capability(capability);
            let result = match outcome {
                Ok(reference) => {
                    let handle = portable
                        .alloc_nonzero_handle()
                        .expect("capacity prechecked under lock");
                    portable.insert_capability_ref(
                        handle.get(),
                        instance_id.get(),
                        Arc::new(reference),
                    );
                    BunCapabilityHandleProjection::Ok {
                        handle: handle.get(),
                    }
                }
                Err(error) => BunCapabilityHandleProjection::Error {
                    error: error.into(),
                },
            };
            portable_json(result)
        })
    })
}

/// Entrypoint #30: drop one Worker-local borrowed capability reference `handle`.
pub extern "C" fn drop_capability_ref(handle: u32) {
    bun_ffi_guard((), || {
        if handle == 0 {
            return;
        }
        MANAGED.with(|slot| {
            if let Some(bridge) = slot.borrow().upgrade() {
                let removed = bridge.portable.lock().remove_capability_ref(handle);
                drop(removed);
            }
        });
    });
}

/// Entrypoint #31: invoke a borrowed capability reference `handle` asynchronously.
///
/// # Safety
///
/// If `data` is non-null, it must point to a NUL-terminated UTF-8 JSON buffer
/// within `16 MiB + 1` readable bytes.
pub unsafe extern "C" fn invoke_capability(request: i32, handle: u32, data: *const c_char) -> i32 {
    bun_ffi_guard(0, || {
        let Some(request_id) = positive_ffi_u32(request) else {
            return 0;
        };
        if handle == 0 {
            return 0;
        }
        // SAFETY: Caller contract upholds bounded readability of `data`.
        let Some(packet) =
            (unsafe { decode_ffi_json::<BunPortablePacket>(data, MAX_SERVICE_JSON_BYTES) })
                .and_then(|packet| ValuePacket::try_from(packet).ok())
        else {
            return 0;
        };
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return 0;
            };
            let reference = bridge
                .portable
                .lock()
                .capability_refs
                .get(&handle)
                .map(|(_, reference)| Arc::clone(reference));
            let Some(reference) = reference else { return 0 };
            cordis_core::__internal::detach_completion(async move {
                let result = match reference.invoke(packet).await {
                    Ok(packet) => BunPortablePacket::try_from(packet)
                        .ok()
                        .map(|packet| BunPortableInvoke::Ok { packet }),
                    Err(error) => {
                        let receipt = match &error {
                            PortableCapabilityError::Provider(failure) => failure.receipt.clone(),
                            _ => None,
                        }
                        .unwrap_or(PortableFailureReceipt {
                            invocation: u64::from(request_id.get()),
                            provider: None,
                            reference: Some(u64::from(handle)),
                        });
                        Some(BunPortableInvoke::Error {
                            error: error.into(),
                            receipt: Some(receipt.into()),
                        })
                    }
                };
                publish_portable_reply(
                    &bridge,
                    request_id.get(),
                    result.map(BunPortableReply::Service),
                );
            });
            1
        })
    })
}

fn capability_unit(
    outcome: Result<(), PortableCapabilityError>,
) -> PortableCapabilityUnitProjection {
    match outcome {
        Ok(()) => PortableCapabilityUnitProjection::Ok,
        Err(error) => PortableCapabilityUnitProjection::Error {
            error: error.into(),
        },
    }
}

/// Entrypoint #32: release an owned portable capability `handle` asynchronously.
pub extern "C" fn release_capability(request: i32, handle: u32) -> i32 {
    bun_ffi_guard(0, || {
        let Some(request_id) = positive_ffi_u32(request) else {
            return 0;
        };
        if handle == 0 {
            return 0;
        }
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return 0;
            };
            let owned = bridge.portable.lock().remove_capability_owner(handle);
            let Some((_, owned)) = owned else { return 0 };
            cordis_core::__internal::detach_completion(async move {
                let result = capability_unit(owned.release().await);
                publish_portable_reply(
                    &bridge,
                    request_id.get(),
                    Some(BunPortableReply::CapabilityUnit(result)),
                );
            });
            1
        })
    })
}

/// Entrypoint #33: open a bounded credit-controlled capability stream on `handle`.
pub extern "C" fn open_capability_stream(handle: u32, credit: u32) -> *mut c_char {
    bun_ffi_guard(std::ptr::null_mut(), || {
        if handle == 0 {
            return std::ptr::null_mut();
        }
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return std::ptr::null_mut();
            };
            let mut portable = bridge.portable.lock();
            let Some((owner, reference)) = portable.capability_refs.get(&handle) else {
                return std::ptr::null_mut();
            };
            let (owner, reference) = (*owner, Arc::clone(reference));
            if !portable.ensure_handle_capacity(2) {
                return std::ptr::null_mut();
            }
            let outcome = match reference.open_stream(credit as usize) {
                Ok((sender, receiver)) => {
                    let sender_id = portable
                        .alloc_nonzero_handle()
                        .expect("capacity prechecked under lock")
                        .get();
                    let receiver_id = portable
                        .alloc_nonzero_handle()
                        .expect("capacity prechecked under lock")
                        .get();
                    portable.insert_stream_sender(
                        sender_id,
                        BunStreamHalf {
                            owner,
                            pair: sender_id,
                            endpoint: Arc::new(sender),
                        },
                    );
                    portable.insert_stream_receiver(
                        receiver_id,
                        BunStreamHalf {
                            owner,
                            pair: sender_id,
                            endpoint: Arc::new(BunStreamReceiver::new(receiver)),
                        },
                    );
                    PortableCapabilityStreamProjection::Ok {
                        sender: sender_id,
                        receiver: receiver_id,
                    }
                }
                Err(error) => PortableCapabilityStreamProjection::Error {
                    error: error.into(),
                },
            };
            portable_json(outcome)
        })
    })
}

/// Entrypoint #34: send one packet over capability stream sender `handle`.
///
/// # Safety
///
/// If `data` is non-null, it must point to a NUL-terminated UTF-8 JSON buffer
/// within `16 MiB + 1` readable bytes.
pub unsafe extern "C" fn send_capability_stream(
    request: i32,
    handle: u32,
    data: *const c_char,
) -> i32 {
    bun_ffi_guard(0, || {
        let Some(request_id) = positive_ffi_u32(request) else {
            return 0;
        };
        if handle == 0 {
            return 0;
        }
        // SAFETY: Caller contract upholds bounded readability of `data`.
        let Some(packet) =
            (unsafe { decode_ffi_json::<BunPortablePacket>(data, MAX_SERVICE_JSON_BYTES) })
                .and_then(|packet| ValuePacket::try_from(packet).ok())
        else {
            return 0;
        };
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return 0;
            };
            let sender = bridge
                .portable
                .lock()
                .stream_senders
                .get(&handle)
                .map(|half| Arc::clone(&half.endpoint));
            let Some(sender) = sender else { return 0 };
            cordis_core::__internal::detach_completion(async move {
                let outcome = capability_unit(sender.send(packet).await);
                publish_portable_reply(
                    &bridge,
                    request_id.get(),
                    Some(BunPortableReply::CapabilityUnit(outcome)),
                );
            });
            1
        })
    })
}

/// Entrypoint #35: grant `credit` items on capability stream receiver `handle`.
pub extern "C" fn grant_capability_stream(handle: u32, credit: u32) -> *mut c_char {
    bun_ffi_guard(std::ptr::null_mut(), || {
        if handle == 0 {
            return std::ptr::null_mut();
        }
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return std::ptr::null_mut();
            };
            let receiver = bridge
                .portable
                .lock()
                .stream_receivers
                .get(&handle)
                .map(|half| Arc::clone(&half.endpoint));
            let Some(receiver) = receiver else {
                return std::ptr::null_mut();
            };
            portable_json(capability_unit(receiver.inner.grant(credit as usize)))
        })
    })
}

/// Entrypoint #36: receive the next packet (or `Closed`) from capability stream receiver `handle`.
pub extern "C" fn receive_capability_stream(request: i32, handle: u32) -> i32 {
    bun_ffi_guard(0, || {
        let Some(request_id) = positive_ffi_u32(request) else {
            return 0;
        };
        if handle == 0 {
            return 0;
        }
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return 0;
            };
            let receiver = bridge
                .portable
                .lock()
                .stream_receivers
                .get(&handle)
                .map(|half| Arc::clone(&half.endpoint));
            let Some(receiver) = receiver else { return 0 };
            cordis_core::__internal::detach_completion(async move {
                let _permit = receiver.receive_gate.acquire().await;
                let outcome = match receiver.inner.recv_shared().await {
                    Ok(Some(packet)) => BunPortablePacket::try_from(packet)
                        .ok()
                        .map(|packet| BunCapabilityReceive::Item { packet }),
                    Ok(None) => Some(BunCapabilityReceive::Closed),
                    Err(error) => Some(BunCapabilityReceive::Error {
                        error: error.into(),
                    }),
                };
                publish_portable_reply(
                    &bridge,
                    request_id.get(),
                    outcome.map(BunPortableReply::CapabilityReceive),
                );
            });
            1
        })
    })
}

/// Entrypoint #37: close a paired `(sender, receiver)` capability stream (`NonZeroU32` both halves).
pub extern "C" fn close_capability_stream(request: i32, sender: u32, receiver: u32) -> i32 {
    bun_ffi_guard(0, || {
        let Some(request_id) = positive_ffi_u32(request) else {
            return 0;
        };
        let (Some(sender_id), Some(receiver_id)) =
            (NonZeroU32::new(sender), NonZeroU32::new(receiver))
        else {
            return 0;
        };
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return 0;
            };
            let (dropped_sender, endpoint) = {
                let mut portable = bridge.portable.lock();
                let Some(half) = portable.stream_receivers.get(&receiver_id.get()) else {
                    return 0;
                };
                let Some(other) = portable.stream_senders.get(&sender_id.get()) else {
                    return 0;
                };
                if other.pair != half.pair || other.owner != half.owner {
                    return 0;
                }
                let sender_half = portable
                    .remove_stream_sender(sender_id.get())
                    .expect("sender held by lock");
                let receiver_half = portable
                    .remove_stream_receiver(receiver_id.get())
                    .expect("receiver held by lock");
                (sender_half, receiver_half.endpoint)
            };
            drop(dropped_sender);
            cordis_core::__internal::detach_completion(async move {
                let outcome = capability_unit(endpoint.inner.close().await);
                publish_portable_reply(
                    &bridge,
                    request_id.get(),
                    Some(BunPortableReply::CapabilityUnit(outcome)),
                );
            });
            1
        })
    })
}

/// Entrypoint #38: close a split receiver-only capability stream half (`NonZeroU32` receiver).
pub extern "C" fn close_capability_receiver(request: i32, receiver: u32) -> i32 {
    bun_ffi_guard(0, || {
        let Some(request_id) = positive_ffi_u32(request) else {
            return 0;
        };
        let Some(receiver_id) = NonZeroU32::new(receiver) else {
            return 0;
        };
        MANAGED.with(|slot| {
            let Some(bridge) = slot.borrow().upgrade() else {
                return 0;
            };
            let endpoint = {
                let mut portable = bridge.portable.lock();
                let Some(receiver_half) = portable.remove_stream_receiver(receiver_id.get()) else {
                    return 0;
                };
                receiver_half.endpoint
            };
            cordis_core::__internal::detach_completion(async move {
                let outcome = capability_unit(endpoint.inner.close().await);
                publish_portable_reply(
                    &bridge,
                    request_id.get(),
                    Some(BunPortableReply::CapabilityUnit(outcome)),
                );
            });
            1
        })
    })
}

async fn bootstrap_bun_worker(
    runtime_id: NonZeroU32,
    domain: &Arc<Domain>,
    upstream: Option<&Path>,
    node_type_parser: Option<String>,
) -> anyhow::Result<()> {
    let mut bindings = serde_json::Value::Object(
        [
            (
                "configureInterrupt",
                (configure_interrupt as *const ()).addr(),
            ),
            ("detachInterrupt", (detach_interrupt as *const ()).addr()),
            ("fenceWorker", (fence_worker as *const ()).addr()),
            (
                "configureManagedReply",
                (configure_managed_reply as *const ()).addr(),
            ),
            (
                "detachManagedReply",
                (detach_managed_reply as *const ()).addr(),
            ),
            ("updateManaged", (update_managed as *const ()).addr()),
            ("register", (register as *const ()).addr()),
            (
                "validateGeneration",
                (WorkerProjections::validate_generation as *const ()).addr(),
            ),
            (
                "read",
                (WorkerProjections::read_fiber_metadata as *const ()).addr(),
            ),
            (
                "rootService",
                (WorkerProjections::root_service as *const ()).addr(),
            ),
            (
                "lookupService",
                (WorkerProjections::lookup_service as *const ()).addr(),
            ),
            (
                "provideService",
                (WorkerProjections::provide_service as *const ()).addr(),
            ),
            (
                "setService",
                (WorkerProjections::set_service as *const ()).addr(),
            ),
            (
                "registerListener",
                (WorkerProjections::register_listener as *const ()).addr(),
            ),
            (
                "listenerCandidate",
                (WorkerProjections::listener_candidate as *const ()).addr(),
            ),
            ("emit", (WorkerProjections::emit as *const ()).addr()),
            (
                "registerMixin",
                (WorkerProjections::register_mixin as *const ()).addr(),
            ),
            (
                "removeMixin",
                (WorkerProjections::remove_mixin as *const ()).addr(),
            ),
            (
                "startChild",
                (WorkerProjections::start_child as *const ()).addr(),
            ),
            (
                "waitChild",
                (WorkerProjections::wait_child as *const ()).addr(),
            ),
            (
                "replaceChildren",
                (WorkerProjections::replace_children as *const ()).addr(),
            ),
            (
                "restartChild",
                (WorkerProjections::restart_child as *const ()).addr(),
            ),
            (
                "readyChild",
                (WorkerProjections::ready_child as *const ()).addr(),
            ),
            (
                "disposeChild",
                (WorkerProjections::dispose_child as *const ()).addr(),
            ),
            (
                "finishChild",
                (WorkerProjections::finish_child as *const ()).addr(),
            ),
            (
                "configureChildReactivation",
                (WorkerProjections::configure_child_reactivation as *const ()).addr(),
            ),
            (
                "stopChildNotifications",
                (WorkerProjections::stop_child_notifications as *const ()).addr(),
            ),
            (
                "newRegistryIdentity",
                (WorkerProjections::new_registry_identity as *const ()).addr(),
            ),
            (
                "hasRegistryIdentity",
                (WorkerProjections::has_registry_identity as *const ()).addr(),
            ),
            (
                "replaceRegistryIdentity",
                (WorkerProjections::replace_registry_identity as *const ()).addr(),
            ),
            (
                "releaseRegistryIdentity",
                (WorkerProjections::release_registry_identity as *const ()).addr(),
            ),
            (
                "registryFibers",
                (WorkerProjections::registry_fibers as *const ()).addr(),
            ),
            (
                "registryIdentityLive",
                (WorkerProjections::registry_identity_live as *const ()).addr(),
            ),
            (
                "registrySize",
                (WorkerProjections::registry_size as *const ()).addr(),
            ),
            (
                "resolveRegistryIdentity",
                (WorkerProjections::resolve_registry_identity as *const ()).addr(),
            ),
            (
                "resolveMixin",
                (WorkerProjections::resolve_mixin as *const ()).addr(),
            ),
            (
                "rootEventAnchor",
                (WorkerProjections::root_event_anchor as *const ()).addr(),
            ),
            (
                "removeListener",
                (WorkerProjections::remove_listener as *const ()).addr(),
            ),
            (
                "configureEffectWake",
                (WorkerProjections::configure_effect_wake as *const ()).addr(),
            ),
            (
                "settleEffect",
                (WorkerProjections::settle_effect as *const ()).addr(),
            ),
            (
                "stopEffectDispatch",
                (WorkerProjections::stop_effect_dispatch as *const ()).addr(),
            ),
            (
                "openEffect",
                (WorkerProjections::open_effect as *const ()).addr(),
            ),
            (
                "closeEffect",
                (WorkerProjections::close_effect as *const ()).addr(),
            ),
            (
                "release",
                (WorkerProjections::release_fiber_metadata as *const ()).addr(),
            ),
            (
                "listenerIsRegistered",
                (WorkerProjections::listener_is_registered as *const ()).addr(),
            ),
            (
                "publishPackageReply",
                (publish_package_reply as *const ()).addr(),
            ),
            (
                "configurePortableReply",
                (configure_portable_reply as *const ()).addr(),
            ),
            (
                "detachPortableReply",
                (detach_portable_reply as *const ()).addr(),
            ),
            (
                "takePortableReply",
                (take_portable_reply as *const ()).addr(),
            ),
            (
                "retirePortableReferences",
                (retire_portable_references as *const ()).addr(),
            ),
            ("resolvePortable", (resolve_portable as *const ()).addr()),
            ("invokePortable", (invoke_portable as *const ()).addr()),
            (
                "configurePortableProvider",
                (configure_portable_provider as *const ()).addr(),
            ),
            ("providePortable", (provide_portable as *const ()).addr()),
            (
                "takePortableProviderCall",
                (take_portable_provider_call as *const ()).addr(),
            ),
            (
                "finishPortableProviderCall",
                (finish_portable_provider_call as *const ()).addr(),
            ),
            (
                "registerPortableEvent",
                (register_portable_event as *const ()).addr(),
            ),
            (
                "removePortableEvent",
                (remove_portable_event as *const ()).addr(),
            ),
            (
                "queryPortableEvent",
                (query_portable_event as *const ()).addr(),
            ),
            (
                "startPortableWaterfall",
                (start_portable_waterfall as *const ()).addr(),
            ),
            (
                "resumePortableWaterfall",
                (resume_portable_waterfall as *const ()).addr(),
            ),
            ("callPortableNext", (call_portable_next as *const ()).addr()),
            (
                "consumeEventFailureReceipt",
                (consume_event_failure_receipt as *const ()).addr(),
            ),
            ("issueCapability", (issue_capability as *const ()).addr()),
            ("moveCapability", (move_capability as *const ()).addr()),
            ("borrowCapability", (borrow_capability as *const ()).addr()),
            (
                "dropCapabilityRef",
                (drop_capability_ref as *const ()).addr(),
            ),
            ("invokeCapability", (invoke_capability as *const ()).addr()),
            (
                "releaseCapability",
                (release_capability as *const ()).addr(),
            ),
            (
                "openCapabilityStream",
                (open_capability_stream as *const ()).addr(),
            ),
            (
                "sendCapabilityStream",
                (send_capability_stream as *const ()).addr(),
            ),
            (
                "grantCapabilityStream",
                (grant_capability_stream as *const ()).addr(),
            ),
            (
                "receiveCapabilityStream",
                (receive_capability_stream as *const ()).addr(),
            ),
            (
                "closeCapabilityStream",
                (close_capability_stream as *const ()).addr(),
            ),
            (
                "closeCapabilityReceiver",
                (close_capability_receiver as *const ()).addr(),
            ),
            ("invokeWithClaims", (invoke_with_claims as *const ()).addr()),
            (
                "ackProviderRetirement",
                (acknowledge_provider_retirement as *const ()).addr(),
            ),
            (
                "readFiberState",
                (WorkerProjections::read_fiber_state as *const ()).addr(),
            ),
        ]
        .into_iter()
        .map(|(name, address)| (name.to_owned(), address.into()))
        .collect(),
    );
    bindings["runtimeId"] = serde_json::Value::from(runtime_id.get());
    if let Some(path) = upstream {
        bindings["upstream"] = serde_json::to_value(path)?;
    }
    if let Some(source) = node_type_parser {
        bindings["nodeTypeParser"] = source.into();
    }
    if domain
        .call_payload(c"startNativeCordisFacade", 0, bindings.to_string().into())
        .await?
        != 0
    {
        anyhow::bail!("Bun Worker refused bootstrap");
    }
    Ok(())
}

/// Embedded Bun runtime for a Rust-owned Cordis plugin graph.
pub struct BunRuntime {
    registration: RuntimeRegistration,
    domain: Arc<Domain>,
    projections: Arc<WorkerProjections>,
    managed: Arc<ManagedBridge>,
    control: Arc<Control>,
}

impl BunRuntime {
    /// Start the runtime using the installed host module directory and optional
    /// bundled Node TypeScript parser source.
    pub async fn start(
        host_modules: &Path,
        node_type_parser: Option<String>,
    ) -> anyhow::Result<Self> {
        Self::start_worker(
            &host_modules.join("bun_worker_host.mjs"),
            None,
            node_type_parser,
        )
        .await
    }

    #[doc(hidden)]
    pub async fn start_with_controller(
        controller: &Path,
        upstream: Option<&Path>,
    ) -> anyhow::Result<Self> {
        Self::start_worker(controller, upstream, None).await
    }

    async fn start_worker(
        controller: &Path,
        upstream: Option<&Path>,
        node_type_parser: Option<String>,
    ) -> anyhow::Result<Self> {
        let runtime_id = alloc_runtime_id()?;
        let domain = Domain::start()?;
        if let Err(error) = domain.import(controller).await {
            return match domain.close() {
                Ok(()) => Err(error.into()),
                Err(close) => Err(anyhow::Error::from(error).context(format!(
                    "Bun control VM failed to close after import failure: {close}"
                ))),
            };
        }
        let domain = Arc::new(domain);
        let projections = Arc::new(WorkerProjections::default());
        let managed = Arc::new(ManagedBridge {
            projections: Arc::downgrade(&projections),
            ..ManagedBridge::default()
        });
        let control = Arc::new(Control {
            wake: Mutex::new(None),
            projections: Arc::downgrade(&projections),
            managed: Arc::downgrade(&managed),
        });
        RUNTIMES.lock().insert(
            runtime_id,
            RuntimeSlot {
                control: Arc::downgrade(&control),
                bootstrap: Some((Arc::downgrade(&projections), Arc::downgrade(&managed))),
            },
        );
        let runtime = Self {
            registration: RuntimeRegistration(runtime_id),
            domain,
            projections,
            managed,
            control,
        };
        let bootstrap =
            bootstrap_bun_worker(runtime_id, &runtime.domain, upstream, node_type_parser).await;
        if let Some(slot) = RUNTIMES.lock().get_mut(&runtime_id) {
            slot.bootstrap = None;
        }
        if let Err(error) = bootstrap {
            // A Worker may have been created before its ready reply failed.
            // The stop command terminates it and joins it even if the guest
            // cannot process the graceful stop request.
            return match runtime.close().await {
                Ok(_) => Err(error),
                Err(close) => {
                    Err(error.context(format!("Bun shutdown after bootstrap failure: {close:#}")))
                }
            };
        }
        Ok(runtime)
    }

    /// Connect a Catalog executor to the runtime's active Worker.
    pub fn executor(&self) -> Arc<WorkerExecutor> {
        Arc::new(WorkerExecutor::new(
            self.domain.clone(),
            self.projections.clone(),
            c"activateNativeCordisFacade",
            c"retireNativeCordisFacade",
        ))
    }

    /// Bind the Core-owned LoadPlan used for projected Loader updates.
    pub fn bind_managed_loader(
        &self,
        load: ManagedLoad,
        catalog: PreparedTargetCatalog,
        ids: BTreeMap<String, (EntryId, PluginEntry)>,
    ) {
        *self.managed.authority.lock() = Some(ManagedAuthority {
            load,
            catalog: Arc::new(catalog),
            ids,
        });
    }

    /// Inspects package dependency graphs for the given package directories.
    pub async fn inspect_packages(
        &self,
        paths: &[std::path::PathBuf],
    ) -> anyhow::Result<BunPackageDependencies> {
        self.package_request(c"cordisInspectPackages", serde_json::to_value(paths)?)
            .await
    }

    /// Resolves profile package routes for the given specifiers.
    pub async fn resolve_profile_packages(
        &self,
        profile: &std::path::Path,
        specifiers: Vec<&str>,
    ) -> anyhow::Result<std::collections::BTreeMap<String, cordis_js_wire::ProfilePackageRoute>>
    {
        self.package_request(
            c"cordisResolveProfilePackages",
            serde_json::json!([profile, specifiers]),
        )
        .await
    }

    async fn package_request<T: serde::de::DeserializeOwned>(
        &self,
        command: &'static CStr,
        args: serde_json::Value,
    ) -> anyhow::Result<T> {
        let payload = serde_json::to_string(&args)?;
        let managed = self.managed.clone();
        let (status, reply) = self
            .domain
            .run(move |vm| {
                // Keep the reply handoff inside the VM job so it completes even
                // when the async caller stops waiting.
                let status = vm.call_payload(command, 0, &payload);
                let reply = managed.package_reply.lock().take();
                Ok((status?, reply))
            })
            .await?;
        anyhow::ensure!(status == 0, "Bun package request failed");
        let reply =
            reply.ok_or_else(|| anyhow::anyhow!("Bun package request returned no reply"))?;
        Ok(serde_json::from_value(reply)?)
    }

    /// Resolve the DSH Loader bootstrap wait after managed Core admission.
    pub async fn settle_loader(&self, succeeded: bool) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.domain
                .call_i32(c"cordisSettleLoader", i32::from(succeeded))
                .await?
                == 0,
            "Bun Loader refused composition settlement"
        );
        Ok(())
    }

    /// Publish the Worker stdout stream after the foreground is ready.
    pub async fn publish_stdout(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.domain.call_i32(c"cordisPublishStdout", 0).await? == 0,
            "Bun Worker stdout is unavailable"
        );
        Ok(())
    }

    /// Check that the prepared DSH web service is listening only on loopback.
    pub async fn verify_web_origin(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.domain.call_i32(c"cordisVerifyWebOrigin", 0).await? == 0,
            "Bun Web origin validation failed"
        );
        Ok(())
    }

    /// Stop admission and join DSH drivers while their providers are live.
    pub async fn drain_agent_loop(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.domain.call_i32(c"cordisDrainAgentLoop", 0).await? == 0,
            "Bun Worker refused Agent Loop drain"
        );
        Ok(())
    }

    /// Drain one Fiber's guest Effects without withdrawing its Core Services.
    pub async fn drain_fiber_effects(&self, fiber: &cordis_core::FiberId) -> Vec<String> {
        self.projections.drain_fiber_effects(fiber).await
    }

    /// Drain the guest Effects while foreground services are still available.
    pub async fn drain_effects(&self, deferred: &[cordis_core::FiberId]) -> Vec<String> {
        self.projections.drain_effects(deferred).await
    }

    /// Terminate a stuck guest Worker independently of pending lifecycle requests.
    pub fn interrupt(&self) -> anyhow::Result<()> {
        self.control.interrupt()
    }

    /// Shutdown after the Core graph and all associated executors have retired.
    pub async fn close(self) -> anyhow::Result<serde_json::Value> {
        let Self {
            registration,
            domain,
            projections,
            managed: _managed,
            control,
        } = self;
        let live_generations = projections.live_count();
        let interrupt_error = if live_generations != 0 {
            // Fence callbacks before terminating a Worker whose graph failed to retire,
            // folding any interrupt failure into the terminal diagnostic after joining.
            control.interrupt().err()
        } else {
            None
        };
        let status = domain.call_i32(c"stopNativeCordisFacade", 0).await;
        let ledger = projections.terminal_ledger();
        let domain = Arc::try_unwrap(domain)
            .map_err(|_| anyhow::anyhow!("Bun runtime still has an active operation"))?;
        let close = domain.close();
        drop(registration);
        if let Some(interrupt_err) = interrupt_error {
            let mut detail =
                format!("Bun interrupt during live-generation shutdown failed: {interrupt_err:#}");
            match &status {
                Ok(code) if *code != 0 => {
                    detail.push_str(&format!("; Bun Worker refused shutdown ({code})"));
                }
                Err(err) => {
                    detail.push_str(&format!("; stop status failed: {err:#}"));
                }
                Ok(_) => {}
            }
            if let Err(err) = &close {
                detail.push_str(&format!("; domain close failed: {err:#}"));
            }
            anyhow::bail!("{detail}");
        }
        anyhow::ensure!(status? == 0, "Bun Worker refused shutdown");
        close?;
        anyhow::ensure!(
            live_generations == 0,
            "Bun runtime still owned {live_generations} Core generations at shutdown"
        );
        let failures = projections.effect_failures();
        anyhow::ensure!(failures == 0, "{failures} Bun Effect callbacks failed");
        anyhow::ensure!(
            ledger
                .as_object()
                .is_some_and(|counters| counters.values().all(|count| count.as_u64() == Some(0))),
            "Bun Core-backed resources remained at Worker shutdown: {ledger}"
        );
        Ok(ledger)
    }

    #[doc(hidden)]
    pub fn domain(&self) -> &Domain {
        &self.domain
    }

    #[doc(hidden)]
    pub fn live_count(&self) -> usize {
        self.projections.live_count()
    }
}

/// Internal test-facing C-FFI surface for directly driving all 39 Bun host
/// `extern "C" fn` entrypoints without requiring a startup-linked `libbun.so`.
#[doc(hidden)]
pub mod bun_ffi_boundary {
    use super::*;

    pub use super::claims::invoke_with_claims;
    pub use super::{
        BunEventRemoveStatus, acknowledge_provider_retirement, borrow_capability,
        call_portable_next, close_capability_receiver, close_capability_stream,
        configure_interrupt, configure_managed_reply, configure_portable_provider,
        configure_portable_reply, consume_event_failure_receipt, detach_interrupt,
        detach_managed_reply, detach_portable_reply, drop_capability_ref, fence_worker,
        finish_portable_provider_call, grant_capability_stream, invoke_capability, invoke_portable,
        issue_capability, move_capability, open_capability_stream, provide_portable,
        publish_package_reply, query_portable_event, receive_capability_stream, register,
        register_portable_event, release_capability, remove_portable_event, resolve_portable,
        resume_portable_waterfall, retire_portable_references, send_capability_stream,
        start_portable_waterfall, take_portable_provider_call, take_portable_reply, update_managed,
    };

    /// Snapshot of all portable consumer tables inside `ManagedBridge`.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct BunPortableTableCounts {
        pub references: usize,
        pub capability_owners: usize,
        pub capability_refs: usize,
        pub stream_senders: usize,
        pub stream_receivers: usize,
        pub replies: usize,
        pub registrations: usize,
        pub waterfalls: usize,
        pub provider_retirements: usize,
        pub provider_calls: usize,
        pub next_failures: usize,
        pub event_failure_receipts: usize,
        pub by_instance: usize,
    }

    impl BunPortableTableCounts {
        /// Returns `true` when every portable table and reverse index is empty.
        #[must_use]
        pub const fn is_zero(&self) -> bool {
            self.references == 0
                && self.capability_owners == 0
                && self.capability_refs == 0
                && self.stream_senders == 0
                && self.stream_receivers == 0
                && self.replies == 0
                && self.registrations == 0
                && self.waterfalls == 0
                && self.provider_retirements == 0
                && self.provider_calls == 0
                && self.next_failures == 0
                && self.event_failure_receipts == 0
                && self.by_instance == 0
        }
    }

    /// Arms a one-shot double-panicking payload inside the next `bun_ffi_guard`
    /// invocation on the current thread, incrementing `counter` on both the
    /// primary panic and the secondary `Drop` panic.
    pub fn arm_double_panic_once(counter: &'static AtomicUsize) {
        ARMED_DOUBLE_PANIC.with(|cell| cell.set(Some(counter)));
    }

    /// Clears the current thread's `MANAGED` TLS binding.
    pub fn unbind_current_thread() {
        MANAGED.with(|slot| *slot.borrow_mut() = Weak::new());
    }

    /// Returns whether `runtime_id` currently occupies a slot in `RUNTIMES`.
    #[must_use]
    pub fn runtime_slot_exists(runtime_id: u32) -> bool {
        NonZeroU32::new(runtime_id).is_some_and(|id| RUNTIMES.lock().contains_key(&id))
    }

    /// Pure-Rust harness registering a real `RuntimeSlot` in `RUNTIMES` backed
    /// by live [`WorkerProjections`] and `ManagedBridge` instances.
    pub struct BunFfiTestHarness {
        registration: RuntimeRegistration,
        projections: Arc<WorkerProjections>,
        managed: Arc<ManagedBridge>,
        control: Arc<Control>,
    }

    impl Default for BunFfiTestHarness {
        fn default() -> Self {
            Self::new()
        }
    }

    impl BunFfiTestHarness {
        /// Allocates and registers an isolated runtime slot in `RUNTIMES`.
        #[must_use]
        pub fn new() -> Self {
            let runtime_id = alloc_runtime_id().expect("allocate test Bun runtime id");
            let projections = Arc::new(WorkerProjections::default());
            let managed = Arc::new(ManagedBridge {
                projections: Arc::downgrade(&projections),
                ..ManagedBridge::default()
            });
            let control = Arc::new(Control {
                wake: Mutex::new(None),
                projections: Arc::downgrade(&projections),
                managed: Arc::downgrade(&managed),
            });
            RUNTIMES.lock().insert(
                runtime_id,
                RuntimeSlot {
                    control: Arc::downgrade(&control),
                    bootstrap: Some((Arc::downgrade(&projections), Arc::downgrade(&managed))),
                },
            );
            Self {
                registration: RuntimeRegistration(runtime_id),
                projections,
                managed,
                control,
            }
        }

        /// Returns the positive `runtimeId` assigned to this harness.
        #[must_use]
        pub const fn runtime_id(&self) -> u32 {
            self.registration.0.get()
        }

        /// Returns the underlying [`WorkerProjections`] table.
        #[must_use]
        pub fn projections(&self) -> &Arc<WorkerProjections> {
            &self.projections
        }

        /// Invokes the configured interrupt callback out of lock.
        pub fn trigger_interrupt(&self) -> anyhow::Result<()> {
            self.control.interrupt()
        }

        /// Binds `MANAGED` TLS on the current thread directly to this harness's bridge.
        pub fn bind_managed_tls_on_current_thread(&self) {
            MANAGED.with(|slot| *slot.borrow_mut() = Arc::downgrade(&self.managed));
        }

        /// Binds managed Loader update authority onto this harness.
        pub fn bind_managed_loader(
            &self,
            load: ManagedLoad,
            catalog: PreparedTargetCatalog,
            ids: BTreeMap<String, (EntryId, PluginEntry)>,
        ) {
            *self.managed.authority.lock() = Some(ManagedAuthority {
                load,
                catalog: Arc::new(catalog),
                ids,
            });
        }

        /// Takes the latest JSON value published via `publish_package_reply`.
        #[must_use]
        pub fn take_package_reply(&self) -> Option<serde_json::Value> {
            self.managed.package_reply.lock().take()
        }

        /// Reads the current monotonic portable handle cursor (`portable.next`).
        #[must_use]
        pub fn handle_cursor(&self) -> u32 {
            self.managed.portable.lock().next
        }

        /// Overrides the monotonic portable handle cursor (`portable.next`).
        pub fn set_handle_cursor(&self, next: u32) {
            self.managed.portable.lock().next = next;
        }

        /// Overrides the monotonic provider call cursor (`portable.next_provider_call`).
        pub fn set_provider_call_cursor(&self, next: u32) {
            self.managed.portable.lock().next_provider_call = next;
        }

        /// Returns live entry counts across all portable tables and `by_instance`.
        #[must_use]
        pub fn portable_counts(&self) -> BunPortableTableCounts {
            let p = self.managed.portable.lock();
            BunPortableTableCounts {
                references: p.references.len(),
                capability_owners: p.capability_owners.len(),
                capability_refs: p.capability_refs.len(),
                stream_senders: p.stream_senders.len(),
                stream_receivers: p.stream_receivers.len(),
                replies: p.replies.len(),
                registrations: p.registrations.len(),
                waterfalls: p.waterfalls.len(),
                provider_retirements: p.provider_retirements.len(),
                provider_calls: p.provider_calls.len(),
                next_failures: p.next_failures.len(),
                event_failure_receipts: p.event_failure_receipts.len(),
                by_instance: p.by_instance.len(),
            }
        }
    }
}
