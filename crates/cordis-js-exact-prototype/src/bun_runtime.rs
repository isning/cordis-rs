use crate::{
    PortableCapabilityHandleProjection, PortableCapabilityStreamProjection,
    PortableContractProjection, PortableErrorProjection, PortableEventContractProjection,
    PortableEventErrorProjection, PortableEventRegistrationProjection, PortableFailureReceipt,
    PortableFailureReceiptProjection, PortableNodeProjection, PortableProvideProjection,
    PortableResolveProjection, PortableServiceEndpoint, PortableServiceError,
    PortableServiceFailure, PortableServiceFuture, PortableServiceRef, ValuePacket,
};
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
use cordis_executor::embedded_bun::{Domain, WorkerExecutor, WorkerProjections};
use cordis_executor::{
    ForeignEventRegistrationError, ForeignPortableWaterfallProgress, ForeignPortableWaterfallTail,
    PortableEventDispatchError, PortableWaterfallSuspensionError,
};
use cordis_loader::{
    ManagedLoad,
    plan::{EntryId, PluginEntry},
};
use cordis_package::PreparedTargetCatalog;
use std::sync::{Arc, Mutex, Weak};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    ffi::{CStr, CString, c_char},
    path::Path,
};

// Bun's FFI uses JSON for framing. Carry Float64 as IEEE-754 bits rather
// than letting JSON coerce NaN/Infinity to null or negative zero to zero.
#[derive(serde::Serialize, serde::Deserialize)]
struct BunPortablePacket {
    root: u32,
    nodes: Vec<BunPortableNode>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum BunPortableNode {
    Float(BunPortableFloat),
    Value(PortableNodeProjection),
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "camelCase")]
enum BunPortableFloat {
    Float64Bits([u32; 2]),
}

impl TryFrom<ValuePacket> for BunPortablePacket {
    type Error = deno_error::JsErrorBox;

    fn try_from(packet: ValuePacket) -> Result<Self, Self::Error> {
        let nodes = packet
            .nodes
            .into_iter()
            .map(|node| match PortableNodeProjection::try_from(node)? {
                PortableNodeProjection::Float64(value) => {
                    let bits = value.to_bits();
                    Ok(BunPortableNode::Float(BunPortableFloat::Float64Bits([
                        (bits >> 32) as u32,
                        bits as u32,
                    ])))
                }
                node => Ok(BunPortableNode::Value(node)),
            })
            .collect::<Result<_, Self::Error>>()?;
        Ok(Self {
            root: packet.root,
            nodes,
        })
    }
}

impl TryFrom<BunPortablePacket> for ValuePacket {
    type Error = deno_error::JsErrorBox;

    fn try_from(packet: BunPortablePacket) -> Result<Self, Self::Error> {
        let nodes = packet
            .nodes
            .into_iter()
            .map(|node| {
                let node = match node {
                    BunPortableNode::Float(BunPortableFloat::Float64Bits([high, low])) => {
                        PortableNodeProjection::Float64(f64::from_bits(
                            (u64::from(high) << 32) | u64::from(low),
                        ))
                    }
                    BunPortableNode::Value(node) => node,
                };
                node.try_into()
            })
            .collect::<Result<_, _>>()?;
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
        suspension: i32,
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
        receipt: Option<i32>,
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
    CapabilityHandle(PortableCapabilityHandleProjection),
    CapabilityReceive(BunCapabilityReceive),
    CapabilityCall(BunCapabilityCall),
}

#[derive(serde::Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum BunPortableProviderOutcome {
    Miss,
    Next {
        receipt: i32,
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

#[derive(Default)]
struct ManagedBridge {
    projections: Weak<WorkerProjections>,
    portable: Mutex<PortableConsumer>,
    authority: Mutex<Option<ManagedAuthority>>,
    reply: Mutex<Option<ManagedReply>>,
    package_reply: Mutex<Option<serde_json::Value>>,
}

type PortableReply = extern "C" fn(i32);

struct BunStreamReceiver {
    inner: PortableStreamReceiver,
    receive_gate: tokio::sync::Mutex<()>,
}

struct BunStreamHalf<T> {
    owner: i32,
    pair: u32,
    endpoint: Arc<T>,
}

#[derive(Default)]
struct PortableConsumer {
    next: u32,
    references: HashMap<u32, (i32, Arc<PortableServiceRef>)>,
    capability_owners: HashMap<u32, (i32, PortableCapabilityOwned)>,
    capability_refs: HashMap<u32, (i32, Arc<PortableCapabilityRef>)>,
    stream_senders: HashMap<u32, BunStreamHalf<PortableStreamSender>>,
    stream_receivers: HashMap<u32, BunStreamHalf<BunStreamReceiver>>,
    reply: Option<PortableReply>,
    replies: HashMap<i32, BunPortableReply>,
    registrations: HashMap<i32, (i32, ListenerRegistration)>,
    waterfalls: HashMap<i32, (i32, ForeignPortableWaterfallTail)>,
    provider_wake: Option<PortableReply>,
    provider_retirements: HashMap<i32, tokio::sync::oneshot::Sender<()>>,
    next_provider_call: i32,
    provider_calls: HashMap<i32, ProviderCall>,
    next_failures: HashMap<i32, (i32, InvocationFailure)>,
    event_failure_receipts: HashMap<u32, (i32, ListenerRegistrationId)>,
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
    instance: i32,
    provider: i32,
    request: Option<BunPortablePacket>,
    next: Option<PortableNext>,
    claims: Option<AdmittedClaims>,
    outcome: tokio::sync::oneshot::Sender<ProviderOutcome>,
}

struct BunPortableEndpoint {
    bridge: Weak<ManagedBridge>,
    instance: i32,
    provider: i32,
}

fn unavailable_provider() -> PortableServiceFailure {
    PortableServiceFailure {
        code: "portable/js-provider-unavailable".into(),
        message: "Bun provider generation is unavailable".into(),
        receipt: None,
        status: None,
    }
}

struct PendingProviderCall {
    bridge: Arc<ManagedBridge>,
    id: i32,
}

impl Drop for PendingProviderCall {
    fn drop(&mut self) {
        let mut portable = self.bridge.portable.lock().expect("Bun portable lock");
        portable.provider_calls.remove(&self.id);
        portable
            .next_failures
            .retain(|_, (call, _)| *call != self.id);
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
                    status: None,
                })?;
            let (outcome, result) = tokio::sync::oneshot::channel();
            let id = {
                let mut portable = bridge.portable.lock().expect("Bun portable lock");
                let wake = portable.provider_wake.ok_or_else(unavailable_provider)?;
                let id = portable
                    .next_provider_call
                    .checked_add(1)
                    .ok_or_else(unavailable_provider)?;
                portable.next_provider_call = id;
                portable.provider_calls.insert(
                    id,
                    ProviderCall {
                        instance,
                        provider,
                        request: Some(request),
                        next,
                        claims,
                        outcome,
                    },
                );
                wake(id);
                id
            };
            let _claim = PendingProviderCall { bridge, id };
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
            status: None,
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

type Bootstrap = (Weak<WorkerProjections>, Weak<ManagedBridge>);
static BOOTSTRAP: Mutex<Option<Bootstrap>> = Mutex::new(None);

struct Control {
    wake: Mutex<Option<extern "C" fn()>>,
    projections: Weak<WorkerProjections>,
    managed: Weak<ManagedBridge>,
}

static CONTROL: Mutex<Option<Weak<Control>>> = Mutex::new(None);

fn active_control() -> Option<Arc<Control>> {
    CONTROL
        .lock()
        .expect("Bun control lock")
        .as_ref()?
        .upgrade()
}

extern "C" fn configure_interrupt(wake: extern "C" fn()) -> i32 {
    let Some(control) = active_control() else {
        return 0;
    };
    *control.wake.lock().expect("Bun interrupt lock") = Some(wake);
    1
}

extern "C" fn detach_interrupt() {
    if let Some(control) = active_control() {
        control.wake.lock().expect("Bun interrupt lock").take();
    }
}

extern "C" fn fence_worker() {
    if let Some(control) = active_control() {
        if let Some(managed) = control.managed.upgrade() {
            managed.reply.lock().expect("Bun managed reply lock").take();
            let mut portable = managed.portable.lock().expect("Bun portable lock");
            portable.detach();
        }
        if let Some(projections) = control.projections.upgrade() {
            projections.interrupt();
        }
    }
}

thread_local! {
    static MANAGED: RefCell<Weak<ManagedBridge>> = RefCell::new(Weak::new());
}

extern "C" fn register() -> i32 {
    let Some((projections, managed)) = BOOTSTRAP.lock().expect("Bun bootstrap lock").take() else {
        return -1;
    };
    MANAGED.with(|slot| *slot.borrow_mut() = managed);
    projections
        .upgrade()
        .map_or(-1, |table| table.bind_current_worker().map_or(-1, |()| 0))
}

pub(crate) type BunPackageDependencies =
    std::collections::BTreeMap<std::path::PathBuf, Option<Vec<String>>>;

unsafe extern "C" fn publish_package_reply(data: *const c_char) -> i32 {
    // The Worker holds the NUL-terminated buffer until this call returns.
    let Ok(reply) =
        serde_json::from_slice::<serde_json::Value>(unsafe { CStr::from_ptr(data) }.to_bytes())
    else {
        return 0;
    };
    MANAGED.with(|slot| {
        let Some(bridge) = slot.borrow().upgrade() else {
            return 0;
        };
        *bridge.package_reply.lock().expect("Bun package reply lock") = Some(reply);
        1
    })
}

extern "C" fn configure_managed_reply(reply: ManagedReply) -> i32 {
    MANAGED.with(|slot| match slot.borrow().upgrade() {
        Some(bridge) => {
            *bridge.reply.lock().expect("Bun managed reply lock") = Some(reply);
            1
        }
        None => 0,
    })
}

extern "C" fn detach_managed_reply() {
    MANAGED.with(|slot| {
        if let Some(bridge) = slot.borrow().upgrade() {
            bridge.reply.lock().expect("Bun managed reply lock").take();
        }
    });
}

unsafe extern "C" fn update_managed(request: i32, data: *const c_char) -> i32 {
    // The Worker retains the NUL-terminated request until this function returns.
    let data = unsafe { CStr::from_ptr(data) };
    let Ok((id, config)) = serde_json::from_slice::<(String, serde_json::Value)>(data.to_bytes())
    else {
        return 0;
    };
    MANAGED.with(|slot| {
        let Some(bridge) = slot.borrow().upgrade() else {
            return 0;
        };
        let Some((load, catalog, entry_id, mut declaration)) = bridge
            .authority
            .lock()
            .expect("Bun managed authority lock")
            .as_ref()
            .and_then(|authority| {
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
        cordis_core::__internal::detach_completion(async move {
            let outcome = match load.entry(&entry_id) {
                Some(entry) => entry
                    .update(declaration, catalog.as_ref())
                    .await
                    .map(|_| ()),
                None => {
                    if let Some(reply) = *bridge.reply.lock().expect("Bun managed reply lock") {
                        reply(request, 0);
                    }
                    return;
                }
            };
            if let Err(error) = &outcome {
                eprintln!("Bun managed configuration update failed: {error}");
            }
            if let Some(reply) = *bridge.reply.lock().expect("Bun managed reply lock") {
                reply(request, i32::from(outcome.is_ok()));
            }
        });
        1
    })
}

fn portable_json(value: impl serde::Serialize) -> *mut c_char {
    serde_json::to_vec(&value)
        .ok()
        .and_then(|bytes| CString::new(bytes).ok())
        .map_or(std::ptr::null_mut(), CString::into_raw)
}

extern "C" fn configure_portable_reply(reply: PortableReply) {
    MANAGED.with(|slot| {
        if let Some(bridge) = slot.borrow().upgrade() {
            bridge.portable.lock().expect("Bun portable lock").reply = Some(reply);
        }
    });
}

extern "C" fn detach_portable_reply() {
    MANAGED.with(|slot| {
        if let Some(bridge) = slot.borrow().upgrade() {
            let mut portable = bridge.portable.lock().expect("Bun portable lock");
            portable.detach();
        }
    });
}

extern "C" fn take_portable_reply(request: i32) -> *mut c_char {
    MANAGED.with(|slot| {
        slot.borrow()
            .upgrade()
            .and_then(|bridge| {
                bridge
                    .portable
                    .lock()
                    .expect("Bun portable lock")
                    .replies
                    .remove(&request)
            })
            .map_or(std::ptr::null_mut(), portable_json)
    })
}

extern "C" fn retire_portable_references(instance: i32) {
    MANAGED.with(|slot| {
        if let Some(bridge) = slot.borrow().upgrade() {
            let mut portable = bridge.portable.lock().expect("Bun portable lock");
            portable
                .references
                .retain(|_, (owner, _)| *owner != instance);
            portable
                .provider_calls
                .retain(|_, call| call.instance != instance);
            portable
                .registrations
                .retain(|_, (owner, _)| *owner != instance);
            portable
                .waterfalls
                .retain(|_, (owner, _)| *owner != instance);
            portable
                .event_failure_receipts
                .retain(|_, (owner, _)| *owner != instance);
            portable
                .capability_owners
                .retain(|_, (owner, _)| *owner != instance);
            portable
                .capability_refs
                .retain(|_, (owner, _)| *owner != instance);
            portable
                .stream_senders
                .retain(|_, half| half.owner != instance);
            portable
                .stream_receivers
                .retain(|_, half| half.owner != instance);
        }
    });
}

extern "C" fn configure_portable_provider(wake: PortableReply) {
    MANAGED.with(|slot| {
        if let Some(bridge) = slot.borrow().upgrade() {
            bridge
                .portable
                .lock()
                .expect("Bun portable lock")
                .provider_wake = Some(wake);
        }
    });
}

unsafe extern "C" fn provide_portable(
    instance: i32,
    provider: i32,
    data: *const c_char,
) -> *mut c_char {
    let descriptor = serde_json::from_slice::<PortableContractProjection>(
        unsafe { CStr::from_ptr(data) }.to_bytes(),
    );
    let Some((service, contract)) = descriptor.ok().and_then(|desc| desc.into_core().ok()) else {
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
            instance,
            provider,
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
}

extern "C" fn take_portable_provider_call(id: i32) -> *mut c_char {
    MANAGED.with(|slot| {
        let Some(bridge) = slot.borrow().upgrade() else {
            return std::ptr::null_mut();
        };
        let mut portable = bridge.portable.lock().expect("Bun portable lock");
        let Some(call) = portable.provider_calls.get_mut(&id) else {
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
                .and_then(|table| table.context(instance).ok())
                .is_none()
            {
                portable.provider_calls.remove(&id);
                return std::ptr::null_mut();
            }
            Some(claims.install(instance, &mut portable))
        } else {
            None
        };
        portable_json((provider, request, has_next, instance, claims))
    })
}

unsafe extern "C" fn finish_portable_provider_call(id: i32, outcome: *const c_char) {
    let outcome = serde_json::from_slice::<BunPortableProviderOutcome>(
        unsafe { CStr::from_ptr(outcome) }.to_bytes(),
    );
    MANAGED.with(|slot| {
        let Some(bridge) = slot.borrow().upgrade() else {
            return;
        };
        let mut portable = bridge.portable.lock().expect("Bun portable lock");
        let Some(call) = portable.provider_calls.remove(&id) else {
            return;
        };
        let result = match outcome {
            Ok(BunPortableProviderOutcome::Ok { packet }) => ValuePacket::try_from(packet)
                .ok()
                .map(|packet| Ok(Some(packet))),
            Ok(BunPortableProviderOutcome::Error {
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
            Ok(BunPortableProviderOutcome::Next { receipt }) => {
                if portable
                    .next_failures
                    .get(&receipt)
                    .is_some_and(|(owner, _)| *owner == id)
                {
                    portable
                        .next_failures
                        .remove(&receipt)
                        .map(|(_, failure)| Err(CallbackFailure::Invocation(failure)))
                } else {
                    None
                }
            }
            Ok(BunPortableProviderOutcome::Panic { diagnostic }) => {
                Some(Err(CallbackFailure::Panic(diagnostic)))
            }
            Ok(BunPortableProviderOutcome::Miss) => Some(Ok(None)),
            Err(_) => None,
        }
        .unwrap_or_else(|| {
            Err(PortableServiceFailure {
                code: "portable/js-provider-invalid-outcome".into(),
                message: "Bun provider returned an invalid portable outcome".into(),
                receipt: None,
                status: None,
            }
            .into())
        });
        portable.next_failures.retain(|_, (owner, _)| *owner != id);
        drop(portable);
        let _ = call.outcome.send(result);
    });
}

unsafe extern "C" fn resolve_portable(instance: i32, data: *const c_char) -> *mut c_char {
    let descriptor = serde_json::from_slice::<PortableContractProjection>(
        unsafe { CStr::from_ptr(data) }.to_bytes(),
    );
    let Some((name, contract)) = descriptor.ok().and_then(|desc| desc.into_core().ok()) else {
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
        match context.try_portable(&name, &contract) {
            Ok(reference) => {
                let mut portable = bridge.portable.lock().expect("Bun portable lock");
                let Some(reference_id) = portable.next_handle() else {
                    return std::ptr::null_mut();
                };
                portable
                    .references
                    .insert(reference_id, (instance, Arc::new(reference)));
                portable_json(PortableResolveProjection::Ok {
                    reference: reference_id,
                })
            }
            Err(error) => portable_json(PortableResolveProjection::Error {
                error: error.into(),
            }),
        }
    })
}

unsafe extern "C" fn invoke_portable(request: i32, reference: u32, data: *const c_char) -> i32 {
    let packet =
        serde_json::from_slice::<BunPortablePacket>(unsafe { CStr::from_ptr(data) }.to_bytes());
    let Some(packet) = packet
        .ok()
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
            .expect("Bun portable lock")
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
            let mut portable = bridge.portable.lock().expect("Bun portable lock");
            portable.publish_reply(request, result.map(BunPortableReply::Service));
        });
        1
    })
}

unsafe extern "C" fn register_portable_event(
    instance: i32,
    listener: i32,
    kind: i32,
    data: *const c_char,
) -> *mut c_char {
    let descriptor = serde_json::from_slice::<PortableEventContractProjection>(
        unsafe { CStr::from_ptr(data) }.to_bytes(),
    );
    let Some(contract) = descriptor
        .ok()
        .and_then(|descriptor| descriptor.into_core().ok())
    else {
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
            instance,
            provider: listener,
        });
        let options = ListenerOptions::default();
        let registration = match kind {
            0 => context.on_portable_query(contract, endpoint, options),
            1 => context.on_portable_observer(contract, endpoint, options),
            2 => context.on_portable_mapper(contract, endpoint, options),
            3 => context.on_portable_around(contract, endpoint, options),
            _ => return std::ptr::null_mut(),
        };
        let result = match registration {
            Ok(registration) => {
                bridge
                    .portable
                    .lock()
                    .expect("Bun portable lock")
                    .registrations
                    .insert(listener, (instance, registration));
                PortableEventRegistrationProjection::Ok {
                    registration: listener as u32,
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
}

extern "C" fn remove_portable_event(instance: i32, listener: i32) -> i32 {
    MANAGED.with(|slot| {
        let Some(bridge) = slot.borrow().upgrade() else {
            return -1;
        };
        if bridge
            .projections
            .upgrade()
            .and_then(|table| table.context(instance).ok())
            .is_none()
        {
            return -1;
        }
        let mut portable = bridge.portable.lock().expect("Bun portable lock");
        let Some((owner, _)) = portable.registrations.get(&listener) else {
            return 0;
        };
        if *owner != instance {
            return -1;
        }
        let (_, registration) = portable
            .registrations
            .remove(&listener)
            .expect("registration was locked");
        drop(portable);
        i32::from(registration.remove())
    })
}

unsafe extern "C" fn query_portable_event(request: i32, instance: i32, data: *const c_char) -> i32 {
    let decoded = serde_json::from_slice::<(PortableEventContractProjection, BunPortablePacket)>(
        unsafe { CStr::from_ptr(data) }.to_bytes(),
    );
    let Some((contract, packet)) = decoded.ok().and_then(|(descriptor, packet)| {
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
            let mut portable = bridge.portable.lock().expect("Bun portable lock");
            let result = match result {
                Ok(QueryOutcome::Miss) => Some(BunPortableEventQuery::Miss),
                Ok(QueryOutcome::Answer(packet)) => BunPortablePacket::try_from(packet)
                    .ok()
                    .map(|packet| BunPortableEventQuery::Answer { packet }),
                Err(error) => {
                    let registration = match &error {
                        PortableEventDispatchError::Dispatch(DispatchError::Invocation(
                            failure,
                        )) => failure.registration_id().cloned(),
                        _ => None,
                    };
                    let live = context.is_some_and(|context| context.validate().is_ok());
                    Some(BunPortableEventQuery::Error {
                        error: portable.event_failure(
                            request,
                            instance,
                            live,
                            error.into(),
                            registration,
                        ),
                    })
                }
            };
            portable.publish_reply(request, result.map(BunPortableReply::Event));
        });
        1
    })
}

impl PortableConsumer {
    fn detach(&mut self) {
        self.reply.take();
        self.provider_wake.take();
        self.references.clear();
        self.capability_owners.clear();
        self.capability_refs.clear();
        self.stream_senders.clear();
        self.stream_receivers.clear();
        self.replies.clear();
        self.provider_retirements.clear();
        self.provider_calls.clear();
        self.next_failures.clear();
        self.registrations.clear();
        self.waterfalls.clear();
        self.event_failure_receipts.clear();
    }

    fn next_handle(&mut self) -> Option<u32> {
        self.next = self.next.checked_add(1)?;
        Some(self.next)
    }

    fn event_failure(
        &mut self,
        request: i32,
        instance: i32,
        live: bool,
        mut error: PortableEventErrorProjection,
        registration: Option<ListenerRegistrationId>,
    ) -> PortableEventErrorProjection {
        if self.reply.is_some()
            && live
            && let Some(registration) = registration
        {
            // Portable request IDs are unique for the life of this Worker.
            let receipt = request as u32;
            self.event_failure_receipts
                .insert(receipt, (instance, registration));
            error.receipt = Some(receipt);
        }
        error
    }

    fn waterfall_failure(
        &mut self,
        request: i32,
        instance: i32,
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

    fn publish_reply(&mut self, request: i32, result: Option<BunPortableReply>) {
        if let Some(reply) = self.reply {
            if let Some(result) = result {
                self.replies.insert(request, result);
            }
            reply(request);
        }
    }

    fn publish_waterfall(&mut self, request: i32, result: BunPortableWaterfall) {
        self.publish_reply(request, Some(BunPortableReply::Waterfall(result)));
    }
}

unsafe extern "C" fn start_portable_waterfall(
    request: i32,
    instance: i32,
    data: *const c_char,
) -> i32 {
    let decoded = serde_json::from_slice::<(PortableEventContractProjection, BunPortablePacket)>(
        unsafe { CStr::from_ptr(data) }.to_bytes(),
    );
    let Some((contract, packet)) = decoded.ok().and_then(|(descriptor, packet)| {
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
            bridge
                .portable
                .lock()
                .expect("Bun portable lock")
                .publish_waterfall(
                    request,
                    BunPortableWaterfall::Error {
                        error: PortableEventErrorProjection::stale(),
                    },
                );
            return 1;
        };
        cordis_core::__internal::detach_completion(async move {
            let result =
                match context.suspend_portable_waterfall(contract, Routing::Unscoped, packet) {
                    Ok(suspension) => suspension.drive().await,
                    Err(error) => Err(error),
                };
            let mut portable = bridge.portable.lock().expect("Bun portable lock");
            if portable.reply.is_none() {
                return;
            }
            let result = match result {
                Ok(ForeignPortableWaterfallProgress::Tail(tail)) if context.validate().is_ok() => {
                    match BunPortablePacket::try_from(tail.args().clone()) {
                        Ok(packet) => {
                            portable.waterfalls.insert(request, (instance, tail));
                            Some(BunPortableWaterfall::Tail {
                                suspension: request,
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
                    request,
                    instance,
                    context.validate().is_ok(),
                    error,
                )),
            };
            portable.publish_reply(request, result.map(BunPortableReply::Waterfall));
        });
        1
    })
}

unsafe extern "C" fn resume_portable_waterfall(
    request: i32,
    suspension: i32,
    data: *const c_char,
) -> i32 {
    let outcome = serde_json::from_slice::<BunWaterfallTailOutcome>(
        unsafe { CStr::from_ptr(data) }.to_bytes(),
    );
    let Ok(outcome) = outcome else { return 0 };
    MANAGED.with(|slot| {
        let Some(bridge) = slot.borrow().upgrade() else {
            return 0;
        };
        let tail = bridge
            .portable
            .lock()
            .expect("Bun portable lock")
            .waterfalls
            .remove(&suspension);
        let Some((instance, tail)) = tail else {
            let message = "portable waterfall suspension is stale or already resumed".to_owned();
            bridge
                .portable
                .lock()
                .expect("Bun portable lock")
                .publish_waterfall(
                    request,
                    BunPortableWaterfall::Error {
                        error: PortableEventErrorProjection {
                            kind: "adapter",
                            diagnostic: message.clone(),
                            message,
                            code: Some("portable/already-used".into()),
                            receipt: None,
                        },
                    },
                );
            return 1;
        };
        let context = bridge
            .projections
            .upgrade()
            .and_then(|table| table.context(instance).ok());
        cordis_core::__internal::detach_completion(async move {
            let result = match outcome {
                BunWaterfallTailOutcome::Ok { packet } => match ValuePacket::try_from(packet) {
                    Ok(packet) => tail.resume(Ok(packet)).await,
                    Err(error) => {
                        tail.resume(Err(PortableEventFailure {
                            code: "portable/js-invalid-tail-packet".into(),
                            message: error.to_string(),
                        }))
                        .await
                    }
                },
                BunWaterfallTailOutcome::Error { code, message } => {
                    tail.resume(Err(PortableEventFailure { code, message }))
                        .await
                }
                BunWaterfallTailOutcome::Panic { diagnostic } => {
                    tail.resume_panic(diagnostic).await
                }
            };
            let mut portable = bridge.portable.lock().expect("Bun portable lock");
            let result = match result {
                Ok(packet) => BunPortablePacket::try_from(packet)
                    .ok()
                    .map(|packet| BunPortableWaterfall::Complete { packet }),
                Err(error) => Some(portable.waterfall_failure(
                    request,
                    instance,
                    context.is_some_and(|context| context.validate().is_ok()),
                    error,
                )),
            };
            portable.publish_reply(request, result.map(BunPortableReply::Waterfall));
        });
        1
    })
}

unsafe extern "C" fn call_portable_next(request: i32, id: i32, data: *const c_char) -> i32 {
    let packet =
        serde_json::from_slice::<BunPortablePacket>(unsafe { CStr::from_ptr(data) }.to_bytes());
    let Some(packet) = packet
        .ok()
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
            .expect("Bun portable lock")
            .provider_calls
            .get(&id)
            .and_then(|call| call.next.clone());
        let Some(next) = next else { return 0 };
        cordis_core::__internal::detach_completion(async move {
            let result = next.call(packet).await;
            let mut portable = bridge.portable.lock().expect("Bun portable lock");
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
                            if portable.provider_calls.contains_key(&id) {
                                portable.next_failures.insert(request, (id, failure));
                                receipt = Some(request);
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
            portable.publish_reply(request, reply.map(BunPortableReply::Next));
        });
        1
    })
}

extern "C" fn consume_event_failure_receipt(instance: i32, receipt: u32) -> i32 {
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
        let mut portable = bridge.portable.lock().expect("Bun portable lock");
        if !portable
            .event_failure_receipts
            .get(&receipt)
            .is_some_and(|(owner, _)| *owner == instance)
        {
            return 0;
        }
        i32::from(portable.event_failure_receipts.remove(&receipt).is_some())
    })
}

fn retire_capability_provider(
    bridge: Weak<ManagedBridge>,
    provider: i32,
) -> PortableCapabilityCleanup {
    PortableCapabilityCleanup::new(move || async move {
        if let Some(bridge) = bridge.upgrade() {
            let acknowledgement = {
                let mut portable = bridge.portable.lock().expect("Bun portable lock");
                portable.provider_wake.map(|wake| {
                    let (ack, receipt) = tokio::sync::oneshot::channel();
                    portable.provider_retirements.insert(provider, ack);
                    // Positive IDs dispatch invocations. Negative IDs retire callbacks.
                    wake(-provider);
                    receipt
                })
            };
            if let Some(acknowledgement) = acknowledgement {
                // The interrupt fence withdraws this waiter before destroying the Worker.
                let _ = acknowledgement.await;
            }
        }
        Ok::<(), std::convert::Infallible>(())
    })
}

extern "C" fn acknowledge_provider_retirement(provider: i32) {
    MANAGED.with(|slot| {
        if let Some(bridge) = slot.borrow().upgrade()
            && let Some(ack) = bridge
                .portable
                .lock()
                .expect("Bun portable lock")
                .provider_retirements
                .remove(&provider)
        {
            let _ = ack.send(());
        }
    });
}

unsafe extern "C" fn issue_capability(
    instance: i32,
    provider: i32,
    data: *const c_char,
) -> *mut c_char {
    if provider <= 0 {
        return std::ptr::null_mut();
    }
    let descriptor = serde_json::from_slice::<PortableContractProjection>(
        unsafe { CStr::from_ptr(data) }.to_bytes(),
    );
    let Some((_, contract)) = descriptor.ok().and_then(|value| value.into_core().ok()) else {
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
        let Some(handle) = bridge
            .portable
            .lock()
            .expect("Bun portable lock")
            .next_handle()
        else {
            return std::ptr::null_mut();
        };
        let endpoint = Arc::new(BunPortableEndpoint {
            bridge: Arc::downgrade(&bridge),
            instance,
            provider,
        });
        let cleanup = retire_capability_provider(Arc::downgrade(&bridge), provider);
        let result =
            match context.issue_portable_capability_with_cleanup(contract, endpoint, cleanup) {
                Ok(owned) => {
                    bridge
                        .portable
                        .lock()
                        .expect("Bun portable lock")
                        .capability_owners
                        .insert(handle, (instance, owned));
                    PortableCapabilityHandleProjection::Ok { handle }
                }
                Err(error) => PortableCapabilityHandleProjection::Error {
                    error: error.into(),
                },
            };
        portable_json(result)
    })
}

unsafe extern "C" fn move_capability(
    instance: i32,
    handle: u32,
    data: *const c_char,
) -> *mut c_char {
    let decoded = serde_json::from_slice::<(PortableContractProjection, BunPortablePacket)>(
        unsafe { CStr::from_ptr(data) }.to_bytes(),
    );
    let Some((contract, packet)) = decoded.ok().and_then(|(descriptor, packet)| {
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
        let mut portable = bridge.portable.lock().expect("Bun portable lock");
        let Some((owner, owned)) = portable.capability_owners.get(&handle) else {
            return std::ptr::null_mut();
        };
        if !live || *owner != instance {
            return portable_json(PortableCapabilityHandleProjection::Error {
                error: PortableCapabilityError::StaleGeneration.into(),
            });
        }
        if owned.contract() != &contract {
            return portable_json(PortableCapabilityHandleProjection::Error {
                error: PortableCapabilityError::ContractMismatch.into(),
            });
        }
        if let Err(error) = packet.validate() {
            return portable_json(PortableCapabilityHandleProjection::Error {
                error: PortableCapabilityError::InvalidPacket(error).into(),
            });
        }
        let Some(replacement) = portable.next_handle() else {
            return std::ptr::null_mut();
        };
        let (_, owned) = portable
            .capability_owners
            .remove(&handle)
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
                portable
                    .capability_owners
                    .insert(replacement, (instance, owned));
                PortableCapabilityHandleProjection::Ok {
                    handle: replacement,
                }
            }
            Err((error, owned)) => {
                portable.capability_owners.insert(handle, (instance, owned));
                PortableCapabilityHandleProjection::Error {
                    error: error.into(),
                }
            }
        };
        portable_json(result)
    })
}

extern "C" fn borrow_capability(instance: i32, owned: u32) -> *mut c_char {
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
        let mut portable = bridge.portable.lock().expect("Bun portable lock");
        let Some((owner, capability)) = portable.capability_owners.get(&owned) else {
            return std::ptr::null_mut();
        };
        if *owner != instance {
            return std::ptr::null_mut();
        }
        let outcome = context.borrow_portable_capability(capability);
        let result = match outcome {
            Ok(reference) => {
                let Some(handle) = portable.next_handle() else {
                    return std::ptr::null_mut();
                };
                portable
                    .capability_refs
                    .insert(handle, (instance, Arc::new(reference)));
                PortableCapabilityHandleProjection::Ok { handle }
            }
            Err(error) => PortableCapabilityHandleProjection::Error {
                error: error.into(),
            },
        };
        portable_json(result)
    })
}

extern "C" fn drop_capability_ref(handle: u32) {
    MANAGED.with(|slot| {
        if let Some(bridge) = slot.borrow().upgrade() {
            bridge
                .portable
                .lock()
                .expect("Bun portable lock")
                .capability_refs
                .remove(&handle);
        }
    });
}

unsafe extern "C" fn invoke_capability(request: i32, handle: u32, data: *const c_char) -> i32 {
    let packet =
        serde_json::from_slice::<BunPortablePacket>(unsafe { CStr::from_ptr(data) }.to_bytes());
    let Some(packet) = packet
        .ok()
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
            .expect("Bun portable lock")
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
                        invocation: request as u64,
                        provider: None,
                        reference: Some(u64::from(handle)),
                    });
                    Some(BunPortableInvoke::Error {
                        error: error.into(),
                        receipt: Some(receipt.into()),
                    })
                }
            };
            bridge
                .portable
                .lock()
                .expect("Bun portable lock")
                .publish_reply(request, result.map(BunPortableReply::Service));
        });
        1
    })
}

extern "C" fn release_capability(request: i32, handle: u32) -> i32 {
    MANAGED.with(|slot| {
        let Some(bridge) = slot.borrow().upgrade() else {
            return 0;
        };
        let owned = bridge
            .portable
            .lock()
            .expect("Bun portable lock")
            .capability_owners
            .remove(&handle);
        let Some((_, owned)) = owned else { return 0 };
        cordis_core::__internal::detach_completion(async move {
            let result = capability_unit(owned.release().await);
            bridge
                .portable
                .lock()
                .expect("Bun portable lock")
                .publish_reply(request, Some(BunPortableReply::CapabilityHandle(result)));
        });
        1
    })
}

extern "C" fn open_capability_stream(handle: u32, credit: u32) -> *mut c_char {
    MANAGED.with(|slot| {
        let Some(bridge) = slot.borrow().upgrade() else {
            return std::ptr::null_mut();
        };
        let mut portable = bridge.portable.lock().expect("Bun portable lock");
        let Some((owner, reference)) = portable.capability_refs.get(&handle) else {
            return std::ptr::null_mut();
        };
        let (owner, reference) = (*owner, Arc::clone(reference));
        let (Some(sender_id), Some(receiver_id)) = (portable.next_handle(), portable.next_handle())
        else {
            return std::ptr::null_mut();
        };
        let outcome = match reference.open_stream(credit as usize) {
            Ok((sender, receiver)) => {
                portable.stream_senders.insert(
                    sender_id,
                    BunStreamHalf {
                        owner,
                        pair: sender_id,
                        endpoint: Arc::new(sender),
                    },
                );
                portable.stream_receivers.insert(
                    receiver_id,
                    BunStreamHalf {
                        owner,
                        pair: sender_id,
                        endpoint: Arc::new(BunStreamReceiver {
                            inner: receiver,
                            receive_gate: Default::default(),
                        }),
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
}

fn capability_unit(
    outcome: Result<(), PortableCapabilityError>,
) -> PortableCapabilityHandleProjection {
    match outcome {
        Ok(()) => PortableCapabilityHandleProjection::Ok { handle: 0 },
        Err(error) => PortableCapabilityHandleProjection::Error {
            error: error.into(),
        },
    }
}

unsafe extern "C" fn send_capability_stream(request: i32, handle: u32, data: *const c_char) -> i32 {
    let decoded =
        serde_json::from_slice::<BunPortablePacket>(unsafe { CStr::from_ptr(data) }.to_bytes());
    let Some(packet) = decoded
        .ok()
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
            .expect("Bun portable lock")
            .stream_senders
            .get(&handle)
            .map(|half| Arc::clone(&half.endpoint));
        let Some(sender) = sender else { return 0 };
        cordis_core::__internal::detach_completion(async move {
            let outcome = capability_unit(sender.send(packet).await);
            bridge
                .portable
                .lock()
                .expect("Bun portable lock")
                .publish_reply(request, Some(BunPortableReply::CapabilityHandle(outcome)));
        });
        1
    })
}

extern "C" fn grant_capability_stream(handle: u32, credit: u32) -> *mut c_char {
    MANAGED.with(|slot| {
        let Some(bridge) = slot.borrow().upgrade() else {
            return std::ptr::null_mut();
        };
        let receiver = bridge
            .portable
            .lock()
            .expect("Bun portable lock")
            .stream_receivers
            .get(&handle)
            .map(|half| Arc::clone(&half.endpoint));
        let Some(receiver) = receiver else {
            return std::ptr::null_mut();
        };
        portable_json(capability_unit(receiver.inner.grant(credit as usize)))
    })
}

extern "C" fn receive_capability_stream(request: i32, handle: u32) -> i32 {
    MANAGED.with(|slot| {
        let Some(bridge) = slot.borrow().upgrade() else {
            return 0;
        };
        let receiver = bridge
            .portable
            .lock()
            .expect("Bun portable lock")
            .stream_receivers
            .get(&handle)
            .map(|half| Arc::clone(&half.endpoint));
        let Some(receiver) = receiver else { return 0 };
        cordis_core::__internal::detach_completion(async move {
            let _gate = receiver.receive_gate.lock().await;
            let outcome = match receiver.inner.recv_shared().await {
                Ok(Some(packet)) => BunPortablePacket::try_from(packet)
                    .ok()
                    .map(|packet| BunCapabilityReceive::Item { packet }),
                Ok(None) => Some(BunCapabilityReceive::Closed),
                Err(error) => Some(BunCapabilityReceive::Error {
                    error: error.into(),
                }),
            };
            bridge
                .portable
                .lock()
                .expect("Bun portable lock")
                .publish_reply(request, outcome.map(BunPortableReply::CapabilityReceive));
        });
        1
    })
}

extern "C" fn close_capability_stream(request: i32, sender: u32, receiver: u32) -> i32 {
    MANAGED.with(|slot| {
        let Some(bridge) = slot.borrow().upgrade() else {
            return 0;
        };
        let endpoint = {
            let mut portable = bridge.portable.lock().expect("Bun portable lock");
            let Some(half) = portable.stream_receivers.get(&receiver) else {
                return 0;
            };
            if sender != 0 {
                let Some(other) = portable.stream_senders.get(&sender) else {
                    return 0;
                };
                if other.pair != half.pair || other.owner != half.owner {
                    return 0;
                }
                portable.stream_senders.remove(&sender);
            }
            portable
                .stream_receivers
                .remove(&receiver)
                .expect("receiver held by lock")
                .endpoint
        };
        cordis_core::__internal::detach_completion(async move {
            let outcome = capability_unit(endpoint.inner.close().await);
            bridge
                .portable
                .lock()
                .expect("Bun portable lock")
                .publish_reply(request, Some(BunPortableReply::CapabilityHandle(outcome)));
        });
        1
    })
}

async fn bootstrap_bun_worker(
    domain: &Arc<Domain>,
    projections: &Arc<WorkerProjections>,
    managed: &Arc<ManagedBridge>,
    upstream: Option<&Path>,
    node_type_parser: Option<String>,
) -> anyhow::Result<()> {
    *BOOTSTRAP.lock().expect("Bun bootstrap lock") =
        Some((Arc::downgrade(projections), Arc::downgrade(managed)));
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
                "service",
                (WorkerProjections::service_op as *const ()).addr(),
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
    domain: Arc<Domain>,
    projections: Arc<WorkerProjections>,
    managed: Arc<ManagedBridge>,
    control: Arc<Control>,
}

impl BunRuntime {
    /// Start the runtime using the installed host module directory.
    pub async fn start(host_modules: &Path) -> anyhow::Result<Self> {
        Self::start_worker(&host_modules.join("bun_worker_host.mjs"), None, None).await
    }

    /// Start with the configured Node runtime's bundled TypeScript parser source.
    pub async fn start_with_node_types(
        host_modules: &Path,
        parser: String,
    ) -> anyhow::Result<Self> {
        Self::start_worker(
            &host_modules.join("bun_worker_host.mjs"),
            None,
            Some(parser),
        )
        .await
    }

    #[cfg(all(test, feature = "v8"))]
    pub(crate) async fn start_with_controller(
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
        *CONTROL.lock().expect("Bun control lock") = Some(Arc::downgrade(&control));
        let runtime = Self {
            domain,
            projections,
            managed,
            control,
        };
        let bootstrap = bootstrap_bun_worker(
            &runtime.domain,
            &runtime.projections,
            &runtime.managed,
            upstream,
            node_type_parser,
        )
        .await;
        BOOTSTRAP.lock().expect("Bun bootstrap lock").take();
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
        *self
            .managed
            .authority
            .lock()
            .expect("Bun managed authority lock") = Some(ManagedAuthority {
            load,
            catalog: Arc::new(catalog),
            ids,
        });
    }

    pub(crate) async fn inspect_packages(
        &self,
        paths: &[std::path::PathBuf],
    ) -> anyhow::Result<BunPackageDependencies> {
        self.package_request(c"cordisInspectPackages", serde_json::to_value(paths)?)
            .await
    }

    pub(crate) async fn resolve_profile_packages(
        &self,
        profile: &std::path::Path,
        specifiers: Vec<&str>,
    ) -> anyhow::Result<std::collections::BTreeMap<String, crate::dsh_web::ProfilePackageRoute>>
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
                let reply = managed
                    .package_reply
                    .lock()
                    .expect("Bun package reply lock")
                    .take();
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
        let wake = self.control.wake.lock().expect("Bun interrupt lock");
        let callback = wake
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Bun interrupt is unavailable"))?;
        callback();
        Ok(())
    }

    /// Shutdown after the Core graph and all associated executors have retired.
    pub async fn close(self) -> anyhow::Result<serde_json::Value> {
        let live_generations = self.projections.live_count();
        if live_generations != 0 {
            // Fence callbacks before terminating a Worker whose graph failed to retire.
            let _ = self.interrupt();
        }
        let status = self.domain.call_i32(c"stopNativeCordisFacade", 0).await;
        let ledger = self.projections.terminal_ledger();
        let domain = Arc::try_unwrap(self.domain)
            .map_err(|_| anyhow::anyhow!("Bun runtime still has an active operation"))?;
        let close = domain.close();
        anyhow::ensure!(status? == 0, "Bun Worker refused shutdown");
        close?;
        anyhow::ensure!(
            live_generations == 0,
            "Bun runtime still owned {live_generations} Core generations at shutdown"
        );
        let failures = self.projections.effect_failures();
        anyhow::ensure!(failures == 0, "{failures} Bun Effect callbacks failed");
        anyhow::ensure!(
            ledger
                .as_object()
                .is_some_and(|counters| counters.values().all(|count| count.as_u64() == Some(0))),
            "Bun Core-backed resources remained at Worker shutdown: {ledger}"
        );
        Ok(ledger)
    }

    #[cfg(all(test, feature = "v8"))]
    pub(crate) fn domain(&self) -> &Domain {
        &self.domain
    }

    #[cfg(all(test, feature = "v8"))]
    pub(crate) fn live_count(&self) -> usize {
        self.projections.live_count()
    }
}
