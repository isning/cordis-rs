use super::child::{self, ActivationStatus, BunChild, ChildExecutor};
use crate::{
    ForeignContext, ForeignHandleError, ForeignMixinError, ForeignMixinRegistration, ForeignPlugin,
};
use cordis_core::__internal::{
    ForeignRegistryIdentity, WeakServiceRealm, downgrade_service_realm,
    fresh_foreign_registry_identity,
};
use cordis_core::effect::EffectRegistration;
use cordis_core::event::{ListenerOptions, ListenerRegistration, ListenerRegistrationId};
use cordis_core::service::{
    ExecutorLocalContract, ExecutorLocalLookupError, ExecutorLocalPublishError,
    ExecutorLocalSetError, ExecutorLocalValue, ServiceName,
};
use cordis_core::sync_dispatch::SyncDispatchSession;
use cordis_core::{Event, FiberId, FiberState, Service};
use parking_lot::Mutex;
use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap};
use std::ffi::{CStr, CString, c_char};
use std::num::NonZeroU32;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::thread::{self, ThreadId};
use tokio::sync::oneshot;

thread_local! {
    static WORKER_TABLE: RefCell<Weak<WorkerProjections>> = const { RefCell::new(Weak::new()) };
}

static NEXT_PROJECTION: AtomicI32 = AtomicI32::new(1);
static NEXT_LISTENER: AtomicI32 = AtomicI32::new(1);
static NEXT_REGISTRY: AtomicI32 = AtomicI32::new(1);
static NEXT_MIXIN: AtomicI32 = AtomicI32::new(1);
static NEXT_EFFECT: AtomicI32 = AtomicI32::new(1);

/// Failure to resolve a Worker-owned Context projection.
#[derive(Debug, thiserror::Error)]
pub enum ProjectionError {
    /// The caller is outside the projection table's Worker thread.
    #[error("foreign operation called from the wrong Bun Worker")]
    WrongWorker,
    /// The projection was never bound or has been retired.
    #[error("Bun Context projection {0} is unavailable")]
    Unavailable(i32),
    /// The integer transport has no remaining unused identifiers.
    #[error("Bun Context projection identifiers exhausted")]
    Exhausted,
    /// Core rejected the generation-bound operation.
    #[error(transparent)]
    Core(#[from] ForeignHandleError),
}

#[inline]
fn ffi_guard<R>(fallback: R, f: impl FnOnce() -> R) -> R {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(fallback)
}

#[inline]
unsafe fn cstr_from_nullable<'a>(ptr: *const c_char) -> Option<&'a CStr> {
    if ptr.is_null() {
        None
    } else {
        // SAFETY: Caller guarantees non-null pointers reference valid NUL-terminated C strings.
        Some(unsafe { CStr::from_ptr(ptr) })
    }
}

struct FiberIdTable {
    map: HashMap<FiberId, u32>,
    next_id: Option<NonZeroU32>,
}

impl Default for FiberIdTable {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            next_id: Some(NonZeroU32::MIN),
        }
    }
}

impl FiberIdTable {
    fn get(&self, fiber: &FiberId) -> Option<u32> {
        self.map.get(fiber).copied()
    }

    fn remove(&mut self, fiber: &FiberId) -> Option<u32> {
        self.map.remove(fiber)
    }

    /// Atomically resolves or assigns monotonically increasing non-zero IDs for
    /// `(root, fiber)` without reusing previously reclaimed IDs or partially
    /// mutating the table on exhaustion.
    fn identify_pair(
        &mut self,
        root: &FiberId,
        fiber: &FiberId,
    ) -> Result<(u32, u32), ProjectionError> {
        let existing_root = self.map.get(root).copied();
        let existing_fiber = self.map.get(fiber).copied();
        let same = root == fiber;
        let needed = match (existing_root, existing_fiber) {
            (Some(_), Some(_)) => 0,
            (None, None) if same => 1,
            (None, None) => 2,
            (None, Some(_)) | (Some(_), None) => 1,
        };
        let (alloc1, alloc2, next_after) = match needed {
            0 => (None, None, self.next_id),
            1 => {
                let id1 = self.next_id.ok_or(ProjectionError::Exhausted)?;
                (Some(id1.get()), None, id1.checked_add(1))
            }
            2 => {
                let id1 = self.next_id.ok_or(ProjectionError::Exhausted)?;
                let id2 = id1.checked_add(1).ok_or(ProjectionError::Exhausted)?;
                (Some(id1.get()), Some(id2.get()), id2.checked_add(1))
            }
            _ => unreachable!(),
        };
        self.next_id = next_after;
        let root_id = match existing_root {
            Some(id) => id,
            None => {
                let id = alloc1.expect("pre-allocated id1");
                self.map.insert(root.clone(), id);
                id
            }
        };
        let fiber_id = if same {
            root_id
        } else {
            match existing_fiber {
                Some(id) => id,
                None => {
                    let id = if existing_root.is_none() {
                        alloc2.expect("pre-allocated id2")
                    } else {
                        alloc1.expect("pre-allocated id1")
                    };
                    self.map.insert(fiber.clone(), id);
                    id
                }
            }
        };
        Ok((root_id, fiber_id))
    }
}

/// Core Context projections belonging to one Bun Worker.
///
/// The host binds the table once during trusted Worker bootstrap. Rust owns
/// every projection lease independently of JavaScript object lifetime.
#[derive(Default)]
pub struct WorkerProjections {
    worker: OnceLock<ThreadId>,
    interrupted: AtomicBool,
    portable_domain: OnceLock<cordis_core::__internal::PortableExecutionDomain>,
    contexts: Mutex<HashMap<i32, ProjectedContext>>,
    fiber_ids: Mutex<FiberIdTable>,
    services: Mutex<HashMap<ExecutorLocalValue, (i32, i32)>>,
    effect_dispatch: Mutex<EffectDispatch>,
    effects: Mutex<EffectIndex>,
    children: Mutex<HashMap<i32, Arc<BunChild>>>,
    child_reactivation: Mutex<Option<extern "C" fn(i32)>>,
    realms: Mutex<HashMap<(u32, String), WeakServiceRealm>>,
    registry: Mutex<HashMap<i32, (u32, ForeignRegistryIdentity)>>,
    mixins: Mutex<HashMap<i32, (i32, ForeignMixinRegistration)>>,
    listeners: Mutex<ListenerIndex>,
}

impl Drop for WorkerProjections {
    fn drop(&mut self) {
        self.interrupt();
    }
}

#[derive(Default)]
struct EffectIndex {
    by_token: BTreeMap<i32, (i32, u32, EffectRegistration)>,
    by_fiber: HashMap<u32, BTreeSet<i32>>,
}

impl EffectIndex {
    fn insert(
        &mut self,
        token: i32,
        projection: i32,
        fiber: u32,
        registration: EffectRegistration,
    ) {
        self.by_token
            .insert(token, (projection, fiber, registration));
        self.by_fiber.entry(fiber).or_default().insert(token);
    }

    fn remove(&mut self, token: i32) -> Option<EffectRegistration> {
        let (_, fiber, registration) = self.by_token.remove(&token)?;
        if let Some(tokens) = self.by_fiber.get_mut(&fiber) {
            tokens.remove(&token);
            if tokens.is_empty() {
                self.by_fiber.remove(&fiber);
            }
        }
        Some(registration)
    }

    fn retire_projection(&mut self, projection: i32, fiber: u32) {
        let tokens: Vec<_> = self
            .by_fiber
            .get(&fiber)
            .into_iter()
            .flatten()
            .copied()
            .filter(|token| self.by_token[token].0 == projection)
            .collect();
        for token in tokens {
            self.remove(token);
        }
    }
}

#[derive(Default)]
struct ListenerIndex {
    by_token: HashMap<i32, (i32, ListenerRegistration)>,
    by_registration: HashMap<ListenerRegistrationId, i32>,
}

#[derive(Default)]
struct EffectDispatch {
    wake: Option<extern "C" fn(i32)>,
    pending: HashMap<i32, oneshot::Sender<bool>>,
    failures: usize,
}

impl EffectDispatch {
    fn detach(&mut self) {
        self.wake = None;
        self.pending.clear();
    }
}

struct ProjectedContext {
    context: ForeignContext,
    root_fiber_id: FiberId,
    fiber_id: FiberId,
    root: u32,
    uid: u32,
}

impl WorkerProjections {
    /// Bind during native bootstrap on the owning Worker thread.
    pub fn bind_current_worker(self: &Arc<Self>) -> Result<(), ProjectionError> {
        WORKER_TABLE.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot
                .upgrade()
                .is_some_and(|bound| !Arc::ptr_eq(&bound, self))
                || self.worker.get_or_init(|| thread::current().id()) != &thread::current().id()
            {
                return Err(ProjectionError::WrongWorker);
            }
            *slot = Arc::downgrade(self);
            Ok(())
        })
    }

    /// Publish a generation projection until the lease is dropped.
    pub fn project(
        self: &Arc<Self>,
        context: ForeignContext,
    ) -> Result<Projection, ProjectionError> {
        let id =
            cordis_core::__internal::fetch_checked_add_one_i32(&NEXT_PROJECTION, Ordering::Relaxed)
                .ok_or(ProjectionError::Exhausted)?;
        self.project_at(id, context)
    }

    pub(super) fn project_at(
        self: &Arc<Self>,
        id: i32,
        context: ForeignContext,
    ) -> Result<Projection, ProjectionError> {
        context
            .bind_portable_execution_domain(
                self.portable_domain
                    .get_or_init(cordis_core::__internal::PortableExecutionDomain::reentrant)
                    .clone(),
            )
            .map_err(|err| match err {
                cordis_core::__internal::PortableCapabilityError::StaleGeneration => {
                    ProjectionError::Core(ForeignHandleError::StaleGeneration)
                }
                other => ProjectionError::Core(ForeignHandleError::Core(other.to_string())),
            })?;
        let fiber = context.fiber_projection()?;
        let root_fiber_id = fiber.root_fiber_id().clone();
        let fiber_id = fiber.fiber_id().clone();
        // Lock hierarchy: always acquire `contexts` before `fiber_ids`.
        let mut contexts = self.contexts.lock();
        let (root, uid) = self
            .fiber_ids
            .lock()
            .identify_pair(&root_fiber_id, &fiber_id)?;
        contexts.insert(
            id,
            ProjectedContext {
                context,
                root_fiber_id,
                fiber_id,
                root,
                uid,
            },
        );
        drop(contexts);
        Ok(Projection {
            id,
            owner: self.clone(),
        })
    }

    /// Fetch the exact Context for a host operation on the owning Worker.
    ///
    /// Call a Core-backed method on the returned capability to enforce
    /// authority at the operation boundary.
    pub fn context(&self, id: i32) -> Result<ForeignContext, ProjectionError> {
        if self.worker.get() != Some(&thread::current().id()) {
            return Err(ProjectionError::WrongWorker);
        }
        let context = self
            .contexts
            .lock()
            .get(&id)
            .map(|entry| entry.context.clone())
            .ok_or(ProjectionError::Unavailable(id))?;
        context.validate()?;
        Ok(context)
    }

    /// Read host-facade metadata from the exact Core generation.
    pub fn fiber_metadata(&self, id: i32) -> Result<serde_json::Value, ProjectionError> {
        let fiber = self.context(id)?.fiber_projection()?;
        let contexts = self.contexts.lock();
        let entry = contexts.get(&id).ok_or(ProjectionError::Unavailable(id))?;
        let state = Self::encode_fiber_state(fiber.state());
        Ok(serde_json::json!({
            "name": fiber.name(),
            "state": state,
            "root": entry.root,
            "uid": entry.uid,
        }))
    }

    fn encode_fiber_state(state: FiberState) -> i32 {
        match state {
            FiberState::Pending => 0,
            FiberState::Loading => 1,
            FiberState::Active => 2,
            FiberState::Failed => 3,
            FiberState::Disposed => 4,
            FiberState::Unloading => 5,
        }
    }

    fn pending_child_state(child: &BunChild) -> i32 {
        match child.handle.lock().as_ref().map(|handle| handle.state()) {
            Some(FiberState::Failed) => 3,
            Some(FiberState::Disposed) => 4,
            _ => 0,
        }
    }

    /// Read the facade state code without allocating a metadata object.
    pub extern "C" fn read_fiber_state(id: i32) -> i32 {
        ffi_guard(4, || {
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 4;
                };
                if let Ok(context) = table.context(id)
                    && let Ok(fiber) = context.fiber_projection()
                {
                    return Self::encode_fiber_state(fiber.state());
                }
                let child = table.children.lock().get(&id).cloned();
                child.as_deref().map_or(4, Self::pending_child_state)
            })
        })
    }

    /// Resolve a typed Service through Core on the owning Worker.
    pub fn try_service<S: Service>(&self, id: i32) -> Result<Arc<S>, ProjectionError> {
        Ok(self.context(id)?.try_service::<S>()?)
    }

    /// Find a live generation that can admit an unscoped root notification.
    pub extern "C" fn root_event_anchor(root: u32) -> i32 {
        ffi_guard(0, || {
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let contexts = table.contexts.lock();
                contexts
                    .iter()
                    .find_map(|(&id, entry)| {
                        (entry.root == root && entry.context.validate().is_ok()).then_some(id)
                    })
                    .unwrap_or(0)
            })
        })
    }

    /// Check the exact live generation without materializing Fiber metadata.
    pub extern "C" fn validate_generation(id: i32) -> i32 {
        ffi_guard(0, || {
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                i32::from(
                    table
                        .contexts
                        .lock()
                        .get(&id)
                        .is_some_and(|entry| entry.context.validate().is_ok()),
                )
            })
        })
    }

    /// FFI entrypoint for the owning Worker's Cordis facade. A null pointer
    /// means the generation is unavailable to this Worker.
    pub extern "C" fn read_fiber_metadata(id: i32) -> *mut c_char {
        ffi_guard(std::ptr::null_mut(), || {
            WORKER_TABLE.with(|slot| {
                slot.borrow()
                    .upgrade()
                    .and_then(|table| table.fiber_metadata(id).ok().or_else(|| {
                        let child = table.children.lock().get(&id).cloned()?;
                        let state = Self::pending_child_state(&child);
                        Some(serde_json::json!({ "name": child.name, "root": child.root, "state": state, "uid": 0 }))
                    }))
                    .and_then(|metadata| CString::new(metadata.to_string()).ok())
                    .map_or(std::ptr::null_mut(), CString::into_raw)
            })
        })
    }

    /// Release the metadata allocated by `read_fiber_metadata`.
    ///
    /// # Safety
    ///
    /// The pointer must be a non-null result from that function or
    /// another metadata entrypoint on this table, released once.
    pub unsafe extern "C" fn release_fiber_metadata(metadata: *mut c_char) {
        ffi_guard((), || {
            if !metadata.is_null() {
                // SAFETY: Ownership of the non-null allocation is transferred by the caller.
                drop(unsafe { CString::from_raw(metadata) });
            }
        });
    }

    /// Start a foreign child using the owning Core Runtime's Registry.
    ///
    /// # Safety
    ///
    /// `input` must point to a readable, NUL-terminated JSON string.
    pub unsafe extern "C" fn start_child(parent: i32, registry: i32, input: *const c_char) -> i32 {
        ffi_guard(0, || {
            // SAFETY: non-null input is borrowed for the duration of this call.
            let Some(input) = (unsafe { cstr_from_nullable(input) }) else {
                return 0;
            };
            let Ok((name, names, realm_keys)) =
                serde_json::from_slice::<(String, Vec<String>, HashMap<String, String>)>(
                    input.to_bytes(),
                )
            else {
                return 0;
            };
            let Some(table) = WORKER_TABLE.with(|slot| slot.borrow().upgrade()) else {
                return 0;
            };
            let Ok(context) = table.context(parent) else {
                return 0;
            };
            let Some(root) = table.contexts.lock().get(&parent).map(|entry| entry.root) else {
                return 0;
            };
            let Some((_, identity)) = table
                .registry
                .lock()
                .get(&registry)
                .filter(|(owner, _)| *owner == root)
                .copied()
            else {
                return 0;
            };
            let Some(id) = cordis_core::__internal::fetch_checked_add_one_i32(
                &NEXT_PROJECTION,
                Ordering::Relaxed,
            ) else {
                return 0;
            };
            let realms = {
                let mut registered = table.realms.lock();
                registered.retain(|_, realm| realm.upgrade().is_some());
                realm_keys
                    .into_iter()
                    .map(|(name, token)| {
                        let key = (root, token);
                        let realm = registered
                            .get(&key)
                            .and_then(WeakServiceRealm::upgrade)
                            .unwrap_or_else(|| {
                                let realm = context.new_service_realm();
                                registered.insert(key, downgrade_service_realm(&realm));
                                realm
                            });
                        (name, realm)
                    })
                    .collect()
            };
            let child = Arc::new(BunChild::new(id, name, root));
            let executor = Arc::new(ChildExecutor {
                table: Arc::downgrade(&table),
                child: child.clone(),
                id,
            });
            {
                let mut children = table.children.lock();
                if table.interrupted.load(Ordering::Acquire) {
                    return 0;
                }
                children.insert(id, child.clone());
            }
            cordis_core::__internal::detach_completion(async move {
                match child::admit(context, executor, identity, names, realms).await {
                    Ok(handle) => child.publish_handle(id, handle),
                    Err(_) => child.settle_admission(id, ActivationStatus::Failed, None),
                }
                child.handle_changed.notify_waiters();
            });
            id
        })
    }

    /// Wait for Core admission without polling or blocking the Bun Worker.
    pub extern "C" fn wait_child(id: i32, waiter: Option<extern "C" fn(i32, i32)>) -> i32 {
        ffi_guard(2, || {
            let Some(waiter) = waiter else {
                return 2;
            };
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 2;
                };
                table
                    .children
                    .lock()
                    .get(&id)
                    .map_or(2, |child| child.wait(waiter))
            })
        })
    }

    /// Acknowledge the result of the guest's child apply.
    pub extern "C" fn finish_child(id: i32, succeeded: i32) -> i32 {
        ffi_guard(0, || {
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let child = table.children.lock().get(&id).cloned();
                i32::from(child.is_some_and(|child| child.finish(succeeded != 0)))
            })
        })
    }

    /// Wait for the Core Fiber to publish its initial settlement.
    pub extern "C" fn ready_child(id: i32, waiter: Option<extern "C" fn(i32, i32)>) -> i32 {
        ffi_guard(0, || {
            let Some(waiter) = waiter else {
                return 0;
            };
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let child = {
                    let children = table.children.lock();
                    let Some(child) = children.get(&id) else {
                        return 0;
                    };
                    child.set_ready_waiter(waiter);
                    child.clone()
                };
                let table = Arc::downgrade(&table);
                cordis_core::__internal::detach_completion(async move {
                    let status = child.ready().await;
                    if let Some(table) = table.upgrade()
                        && !table.interrupted.load(Ordering::Acquire)
                    {
                        child.settle_ready(id, status);
                    }
                });
                1
            })
        })
    }

    /// Start a Core restart of an admitted child occurrence.
    pub extern "C" fn restart_child(id: i32) -> i32 {
        ffi_guard(0, || {
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let Some(child) = table.children.lock().get(&id).cloned() else {
                    return 0;
                };
                let Some(handle) = child.begin_restart() else {
                    return 0;
                };
                let table = Arc::downgrade(&table);
                cordis_core::__internal::detach_completion(async move {
                    let ok = handle.restart().await.is_ok();
                    if let Some(table) = table.upgrade()
                        && !table.interrupted.load(Ordering::Acquire)
                    {
                        child.settle_restart(id, ok);
                    }
                });
                1
            })
        })
    }

    /// Schedule disposal of a child occurrence through Core.
    pub extern "C" fn dispose_child(id: i32, waiter: Option<extern "C" fn(i32, i32)>) -> i32 {
        ffi_guard(0, || {
            let Some(waiter) = waiter else {
                return 0;
            };
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let child = {
                    let children = table.children.lock();
                    let Some(child) = children.get(&id) else {
                        return 0;
                    };
                    if !child.claim_dispose(waiter) {
                        return 0;
                    }
                    child.clone()
                };
                let table = Arc::downgrade(&table);
                cordis_core::__internal::detach_completion(async move {
                    let disposed = child.dispose().await;
                    if let Some(table) = table.upgrade() {
                        if disposed {
                            let was_present = table.children.lock().remove(&id).is_some();
                            if was_present && !table.interrupted.load(Ordering::Acquire) {
                                child.settle_disposal(id, true);
                            }
                        } else if !table.interrupted.load(Ordering::Acquire) {
                            child.settle_disposal(id, false);
                        }
                    }
                });
                1
            })
        })
    }

    /// Admit a Registry replacement for every listed child before publishing its alias.
    ///
    /// # Safety
    ///
    /// `payload` points to NUL-terminated JSON containing child IDs and Service names.
    pub unsafe extern "C" fn replace_children(
        root: u32,
        source: i32,
        target: i32,
        payload: *const c_char,
    ) -> i32 {
        ffi_guard(0, || {
            // SAFETY: non-null payload is borrowed for the duration of this call.
            let Some(payload) = (unsafe { cstr_from_nullable(payload) }) else {
                return 0;
            };
            let Ok((ids, names)) =
                serde_json::from_slice::<(Vec<i32>, Vec<String>)>(payload.to_bytes())
            else {
                return 0;
            };
            WORKER_TABLE.with(|slot| {
            let Some(table) = slot.borrow().upgrade() else {
                return 0;
            };
            let Ok(context) = table.context(Self::root_event_anchor(root)) else {
                return 0;
            };
            let (source, identity) = {
                let registry = table.registry.lock();
                match (registry.get(&source), registry.get(&target)) {
                    (Some(&(source_root, source)), Some(&(target_root, identity)))
                        if source_root == root && target_root == root =>
                    {
                        (source, identity)
                    }
                    _ => return 0,
                }
            };
            let mut unique = std::collections::HashSet::with_capacity(ids.len());
            let Some(children) = ({
                let registered = table.children.lock();
                ids.iter()
                    .map(|id| {
                        if !unique.insert(*id) {
                            return None;
                        }
                        registered
                            .get(id)
                            .filter(|child| child.root == root)
                            .cloned()
                    })
                    .collect::<Option<Vec<_>>>()
            }) else {
                return 0;
            };
            let changes = ids
                .iter()
                .zip(&children)
                .map(|(&id, child)| {
                    let executor = Arc::new(ChildExecutor {
                        table: Arc::downgrade(&table),
                        child: child.clone(),
                        id,
                    });
                    let plugin = ForeignPlugin::new(child.name.clone(), executor);
                    let definition = cordis_core::Plugin::prepare(&plugin, ())?;
                    Ok::<_, std::io::Error>(cordis_core::PreparedChange::from_input::<
                        ForeignPlugin<ChildExecutor>,
                    >(definition))
                })
                .collect::<Result<Vec<_>, _>>();
            let Ok(changes) = changes else { return 0 };
            let Some((handles, prev_statuses)) = BunChild::reserve_replacements(&children) else {
                return 0;
            };
            if context.replace_registry_alias(source, identity).is_err() {
                let missed = BunChild::cancel_replacements(&children, &prev_statuses);
                for (missed_id, missed_child) in missed {
                    if !table.notify_child_reactivation(missed_id) {
                        missed_child.finish(false);
                    }
                }
                return 0;
            }
            let requirements: Vec<_> = names
                .into_iter()
                .map(|name| (ServiceName::new(name), service_contract()))
                .collect();
            for (((id, child), handle), change) in
                ids.into_iter().zip(children).zip(handles).zip(changes)
            {
                let requirements = requirements.clone();
                cordis_core::__internal::detach_completion(async move {
                    let result =
                        cordis_core::__internal::replace_foreign_registry_with_requirements(
                            &handle,
                            change,
                            identity,
                            requirements,
                        )
                        .await;
                    child.settle_restart(id, matches!(result, Ok(FiberState::Pending)));
                });
            }
            1
            })
        })
    }

    /// Register the Worker callback for Core-driven child activation.
    pub extern "C" fn configure_child_reactivation(wake: Option<extern "C" fn(i32)>) -> i32 {
        ffi_guard(0, || {
            let Some(wake) = wake else {
                return 0;
            };
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let mut callback = table.child_reactivation.lock();
                if callback.is_some() || table.interrupted.load(Ordering::Acquire) {
                    return 0;
                }
                *callback = Some(wake);
                1
            })
        })
    }

    pub(super) fn notify_child_reactivation(&self, id: i32) -> bool {
        let wake = *self.child_reactivation.lock();
        if let Some(wake) = wake {
            wake(id);
            true
        } else {
            false
        }
    }

    pub(super) fn notify_child_retirement(&self, projection: i32) {
        let wake = *self.child_reactivation.lock();
        if let Some(wake) = wake {
            wake(-projection);
        }
    }

    /// Detach guest wake callbacks before destroying the Worker.
    pub extern "C" fn stop_child_notifications() {
        ffi_guard((), || {
            WORKER_TABLE.with(|slot| {
                if let Some(table) = slot.borrow().upgrade() {
                    table.detach_children();
                }
            });
        });
    }

    fn detach_children(&self) {
        self.child_reactivation.lock().take();
        let children = std::mem::take(&mut *self.children.lock());
        for child in children.values() {
            child.detach_waiter();
        }
    }

    /// Fence Worker-owned callbacks before the controller interrupts its guest.
    pub fn interrupt(&self) {
        self.interrupted.store(true, Ordering::Release);
        self.detach_children();
        self.effect_dispatch.lock().detach();
    }

    /// Allocate an opaque Core Registry identity scoped to one projected Runtime.
    pub extern "C" fn new_registry_identity(root: u32) -> i32 {
        ffi_guard(0, || {
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                if Self::root_event_anchor(root) == 0 {
                    return 0;
                }
                let Some(token) = cordis_core::__internal::fetch_checked_add_one_i32(
                    &NEXT_REGISTRY,
                    Ordering::Relaxed,
                ) else {
                    return 0;
                };
                table
                    .registry
                    .lock()
                    .insert(token, (root, fresh_foreign_registry_identity()));
                token
            })
        })
    }

    /// Check whether the Worker has an identity projection for this token.
    pub extern "C" fn has_registry_identity(token: i32) -> i32 {
        ffi_guard(0, || {
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                i32::from(table.registry.lock().contains_key(&token))
            })
        })
    }

    /// Resolve alias forwarding through Core inside the requesting Runtime.
    pub extern "C" fn resolve_registry_identity(root: u32, token: i32) -> i32 {
        ffi_guard(0, || {
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let Ok(context) = table.context(Self::root_event_anchor(root)) else {
                    return 0;
                };
                let registry = table.registry.lock();
                let Some(&(owner, identity)) = registry.get(&token) else {
                    return 0;
                };
                if owner != root {
                    return 0;
                }
                let resolved = context.resolve_registry_identity(identity);
                registry
                    .iter()
                    .find_map(|(&candidate, &(owner, identity))| {
                        (owner == root && identity == resolved).then_some(candidate)
                    })
                    .unwrap_or(0)
            })
        })
    }

    /// Install Runtime-local forwarding for future admissions of the source.
    pub extern "C" fn replace_registry_identity(root: u32, source: i32, target: i32) -> i32 {
        ffi_guard(0, || {
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let Ok(context) = table.context(Self::root_event_anchor(root)) else {
                    return 0;
                };
                let registry = table.registry.lock();
                let (Some(&(source_root, source)), Some(&(target_root, target))) =
                    (registry.get(&source), registry.get(&target))
                else {
                    return 0;
                };
                if source_root != root || target_root != root {
                    return 0;
                }
                if context.replace_registry_alias(source, target).is_err() {
                    return 0;
                }
                1
            })
        })
    }

    fn registry_members(&self, root: u32, identity: ForeignRegistryIdentity) -> Vec<i32> {
        let Ok(context) = self.context(Self::root_event_anchor(root)) else {
            return Vec::new();
        };
        let ids = context.registry_fiber_ids::<ForeignPlugin<ChildExecutor>>(identity);
        let children = self.children.lock();
        ids.iter()
            .filter_map(|fiber| {
                children.iter().find_map(|(&id, child)| {
                    child
                        .handle
                        .lock()
                        .as_ref()
                        .is_some_and(|handle| &handle.id() == fiber)
                        .then_some(id)
                })
            })
            .collect()
    }

    /// Encode the current Core Registry members for the Worker.
    pub extern "C" fn registry_fibers(token: i32) -> *mut c_char {
        ffi_guard(std::ptr::null_mut(), || {
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return std::ptr::null_mut();
                };
                let Some((root, identity)) = table.registry.lock().get(&token).copied() else {
                    return std::ptr::null_mut();
                };
                CString::new(serde_json::json!(table.registry_members(root, identity)).to_string())
                    .map_or(std::ptr::null_mut(), CString::into_raw)
            })
        })
    }

    /// Count Registry allocations backed by a Core Fiber in this Runtime.
    pub extern "C" fn registry_size(root: u32) -> u32 {
        ffi_guard(0, || {
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let identities: Vec<_> = table
                    .registry
                    .lock()
                    .values()
                    .filter_map(|(owner, identity)| (*owner == root).then_some(*identity))
                    .collect();
                identities
                    .into_iter()
                    .filter(|identity| !table.registry_members(root, *identity).is_empty())
                    .count()
                    .try_into()
                    .unwrap_or(u32::MAX)
            })
        })
    }

    /// Release a token once Core retains neither an alias nor an occurrence.
    pub extern "C" fn release_registry_identity(token: i32) -> i32 {
        ffi_guard(0, || {
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let Some((root, identity)) = table.registry.lock().get(&token).copied() else {
                    return 0;
                };
                if !table.registry_members(root, identity).is_empty() {
                    return 0;
                }
                if let Ok(context) = table.context(Self::root_event_anchor(root))
                    && context.registry_identity_referenced(identity)
                {
                    return 0;
                }
                i32::from(table.registry.lock().remove(&token).is_some())
            })
        })
    }

    /// Resolve a Service from a root Context's Core realm.
    ///
    /// # Safety
    ///
    /// `name` must point to a readable, NUL-terminated UTF-8 string.
    pub unsafe extern "C" fn root_service(root: u32, name: *const c_char) -> i32 {
        ffi_guard(0, || {
            // SAFETY: the Worker owns the non-null input until this call returns.
            let Some(name) = (unsafe { cstr_from_nullable(name) }).and_then(|s| s.to_str().ok())
            else {
                return 0;
            };
            WORKER_TABLE
                .with(|slot| {
                    let table = slot.borrow().upgrade()?;
                    let context = table.context(Self::root_event_anchor(root)).ok()?;
                    let bound = context
                        .capability()
                        .try_root_executor_local(&ServiceName::new(name), &service_contract())
                        .ok()?;
                    table.services.lock().get(&bound).map(|(_, token)| *token)
                })
                .unwrap_or(0)
        })
    }

    /// Resolve one projected property in the Core Runtime's mixin store.
    ///
    /// # Safety
    ///
    /// `target` must point to a readable, NUL-terminated UTF-8 string.
    pub unsafe extern "C" fn resolve_mixin(id: i32, target: *const c_char) -> *mut c_char {
        ffi_guard(std::ptr::null_mut(), || {
            // SAFETY: the Worker owns the non-null input until this call returns.
            let Some(target) =
                (unsafe { cstr_from_nullable(target) }).and_then(|s| s.to_str().ok())
            else {
                return std::ptr::null_mut();
            };
            let result = WORKER_TABLE.with(|slot| {
                let table = slot.borrow().upgrade()?;
                let context = table.context(id).ok()?;
                let mixin = context.resolve_mixin(target).ok()??;
                let value = serde_json::json!({ "source": mixin.source(), "key": mixin.key() });
                CString::new(value.to_string()).ok()
            });
            result.map_or(std::ptr::null_mut(), CString::into_raw)
        })
    }

    /// Register Core-owned mixins from a JSON `[source, entries]` payload.
    ///
    /// # Safety
    ///
    /// `input` must point to a readable, NUL-terminated JSON string.
    pub unsafe extern "C" fn register_mixin(id: i32, input: *const c_char) -> *mut c_char {
        ffi_guard(std::ptr::null_mut(), || {
            // SAFETY: the Worker owns the non-null input until this call returns.
            let Some(input) = (unsafe { cstr_from_nullable(input) }) else {
                return std::ptr::null_mut();
            };
            let value = WORKER_TABLE.with(|slot| {
                let (source, entries): (String, Vec<(String, String)>) =
                    serde_json::from_slice(input.to_bytes()).ok()?;
                let table = slot.borrow().upgrade()?;
                let context = table.context(id).ok()?;
                let token = cordis_core::__internal::fetch_checked_add_one_i32(
                    &NEXT_MIXIN,
                    Ordering::Relaxed,
                )?;
                let result = match context.register_mixin(source, entries) {
                    Ok(registration) => {
                        let inserted = {
                            let contexts = table.contexts.lock();
                            if contexts.contains_key(&id) {
                                table.mixins.lock().insert(token, (id, registration));
                                None
                            } else {
                                Some(registration)
                            }
                        };
                        if let Some(registration) = inserted {
                            let _ = registration.dispose();
                            return None;
                        }
                        serde_json::json!({ "token": token, "conflict": null })
                    }
                    Err(ForeignMixinError::TargetOccupied { target }) => {
                        serde_json::json!({ "token": 0, "conflict": target })
                    }
                    Err(_) => return None,
                };
                CString::new(result.to_string()).ok()
            });
            value.map_or(std::ptr::null_mut(), CString::into_raw)
        })
    }

    /// Withdraw a mixin registration owned by this exact generation.
    pub extern "C" fn remove_mixin(id: i32, token: i32) -> i32 {
        ffi_guard(0, || {
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let registration = {
                    let mut mixins = table.mixins.lock();
                    if !mixins.get(&token).is_some_and(|(owner, _)| *owner == id) {
                        return 0;
                    }
                    mixins.remove(&token)
                };
                i32::from(registration.is_some_and(|(_, registration)| registration.dispose()))
            })
        })
    }

    /// Invoke a synchronous Service op on the owning Worker.
    ///
    /// # Safety
    ///
    /// `name` must point to a readable, NUL-terminated UTF-8 string for this call.
    pub unsafe extern "C" fn service_op(
        id: i32,
        name: *const c_char,
        operation: i32,
        token: i32,
    ) -> i32 {
        ffi_guard(-1, || {
            // SAFETY: the Worker owns the non-null string buffer until this call returns.
            let Some(name) = (unsafe { cstr_from_nullable(name) }).and_then(|s| s.to_str().ok())
            else {
                return -1;
            };
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return -1;
                };
                table.service(id, ServiceName::new(name), operation, token)
            })
        })
    }

    fn service(&self, id: i32, name: ServiceName, operation: i32, token: i32) -> i32 {
        let Ok(context) = self.context(id) else {
            return -1;
        };
        let contract = service_contract();
        if matches!(operation, 0 | 1) {
            let value = match context
                .try_executor_local(&name, &contract)
                .and_then(|reference| reference.value())
            {
                Ok(value) => value,
                Err(ExecutorLocalLookupError::Unavailable { .. }) => return 0,
                Err(_) => return -1,
            };
            let Some((provider, token)) = self.services.lock().get(&value).copied() else {
                return -1;
            };
            if operation == 1
                && !self
                    .context(provider)
                    .and_then(|context| Ok(context.fiber_projection()?))
                    .is_ok_and(|fiber| fiber.state() == FiberState::Active)
            {
                return 0;
            }
            return token;
        }
        if token <= 0 {
            return -1;
        }
        let Ok(value) = context.bind_executor_local_value(contract.clone()) else {
            return -1;
        };
        let previous = match operation {
            2 => match context.provide_executor_local(name, contract, value.clone()) {
                Ok(_) => None,
                Err(ExecutorLocalPublishError::DuplicatePublication { .. }) => return 1,
                Err(ExecutorLocalPublishError::ContractMismatch { .. }) => return 2,
                Err(_) => return -1,
            },
            3 => match context.set_executor_local(name, contract, value.clone()) {
                Ok(previous) => Some(previous),
                Err(ExecutorLocalSetError::Unavailable { .. }) => return 1,
                Err(ExecutorLocalSetError::ForeignProvider { .. }) => return 2,
                Err(ExecutorLocalSetError::ContractMismatch { .. }) => return 3,
                Err(_) => return -1,
            },
            _ => return -1,
        };
        let contexts = self.contexts.lock();
        let mut services = self.services.lock();
        if let Some(previous) = previous {
            services.remove(&previous);
        }
        if !contexts.contains_key(&id) {
            return -1;
        }
        services.insert(value, (id, token));
        0
    }

    /// Claim guest effects while the foreground graph's Contexts remain live.
    /// Registration order is reversed. The listed Fibers drain last, in the
    /// order supplied, so dependents can use these providers during cleanup.
    pub async fn drain_effects(&self, deferred: &[FiberId]) -> Vec<String> {
        self.drain_effects_matching(None, deferred).await
    }

    /// Drain one Fiber's guest Effects while leaving its Core publications live.
    pub async fn drain_fiber_effects(&self, fiber: &FiberId) -> Vec<String> {
        let uid = self.fiber_ids.lock().get(fiber);
        match uid {
            Some(uid) => self.drain_effects_matching(Some(uid), &[]).await,
            None => Vec::new(),
        }
    }

    async fn drain_effects_matching(&self, only: Option<u32>, deferred: &[FiberId]) -> Vec<String> {
        let priorities = {
            let ids = self.fiber_ids.lock();
            deferred
                .iter()
                .enumerate()
                .filter_map(|(rank, fiber)| ids.get(fiber).map(|uid| (uid, rank + 1)))
                .collect::<HashMap<_, _>>()
        };
        let mut failures = Vec::new();
        let mut ordered = BinaryHeap::new();
        let mut last_seen = 0;
        loop {
            let item = {
                let mut effects = self.effects.lock();
                let range = (Excluded(last_seen), Unbounded);
                // Registrations are inserted synchronously by the owning Worker
                // in token order. Pick up registrations made by a disposer.
                if let Some(uid) = only {
                    if let Some(tokens) = effects.by_fiber.get(&uid) {
                        ordered.extend(tokens.range(range).map(|&token| (Reverse(0), token)));
                    }
                } else {
                    ordered.extend(effects.by_token.range(range).map(|(&token, (_, uid, _))| {
                        (Reverse(priorities.get(uid).copied().unwrap_or(0)), token)
                    }));
                }
                if let Some((&latest, _)) = effects.by_token.last_key_value() {
                    last_seen = last_seen.max(latest);
                }
                // Another drain or a Worker disarm may already have removed it.
                std::iter::from_fn(|| ordered.pop()).find_map(|(_, token)| {
                    effects
                        .remove(token)
                        .map(|registration| (token, registration))
                })
            };
            let Some((token, registration)) = item else {
                return failures;
            };
            if let Err(error) = registration.dispose().await {
                failures.push(format!("Bun Effect {token}: {error}"));
            }
        }
    }

    /// Install the owning Worker's thread-safe Effect dispatcher.
    pub extern "C" fn configure_effect_wake(wake: Option<extern "C" fn(i32)>) -> i32 {
        ffi_guard(0, || {
            let Some(wake) = wake else {
                return 0;
            };
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let mut dispatch = table.effect_dispatch.lock();
                if dispatch.wake.is_some() || table.interrupted.load(Ordering::Acquire) {
                    return 0;
                }
                dispatch.wake = Some(wake);
                1
            })
        })
    }

    /// Complete a dispatched Effect without entering the controller queue.
    pub extern "C" fn settle_effect(token: i32, success: i32) {
        ffi_guard((), || {
            WORKER_TABLE.with(|slot| {
                if let Some(table) = slot.borrow().upgrade() {
                    let mut dispatch = table.effect_dispatch.lock();
                    if let Some(reply) = dispatch.pending.remove(&token) {
                        dispatch.failures += usize::from(success == 0);
                        let _ = reply.send(success != 0);
                    }
                }
            });
        });
    }

    /// Count cleanup callbacks that reported failure, including nested drains.
    pub fn effect_failures(&self) -> usize {
        self.effect_dispatch.lock().failures
    }

    /// Cancel any outstanding dispatch and detach the callback before Worker exit.
    pub extern "C" fn stop_effect_dispatch() {
        ffi_guard((), || {
            WORKER_TABLE.with(|slot| {
                if let Some(table) = slot.borrow().upgrade() {
                    table.effect_dispatch.lock().detach();
                }
            });
        });
    }

    /// Open a Core-owned effect and return its Worker-local callback token.
    /// Zero indicates that the generation cannot register this cleanup.
    pub extern "C" fn open_effect(id: i32) -> i32 {
        ffi_guard(0, || {
            WORKER_TABLE.with(|slot| {
            let Some(table) = slot.borrow().upgrade() else {
                return 0;
            };
            if table.effect_dispatch.lock().wake.is_none() {
                return 0;
            }
            let Ok(context) = table.context(id) else {
                return 0;
            };
            let Some(token) = cordis_core::__internal::fetch_checked_add_one_i32(
                &NEXT_EFFECT,
                Ordering::Relaxed,
            ) else {
                return 0;
            };
            let weak = Arc::downgrade(&table);
            let registration = context.effect(move || async move {
                let table = weak
                    .upgrade()
                    .ok_or_else(|| std::io::Error::other("Bun cleanup domain stopped"))?;
                let (reply, result) = oneshot::channel();
                let wake = {
                    let mut dispatch = table.effect_dispatch.lock();
                    let wake = dispatch
                        .wake
                        .ok_or_else(|| std::io::Error::other("Bun cleanup dispatcher stopped"))?;
                    dispatch.pending.insert(token, reply);
                    wake
                };
                wake(token);
                if result.await == Ok(true) {
                    Ok(())
                } else {
                    Err(std::io::Error::other(format!("Bun effect {token} failed")))
                }
            });
            let Ok(registration) = registration else {
                return 0;
            };
            {
                let contexts = table.contexts.lock();
                if let Some(owner) = contexts.get(&id) {
                    table
                        .effects
                        .lock()
                        .insert(token, id, owner.uid, registration);
                    return token;
                }
            }
            registration.disarm();
            0
            })
        })
    }

    /// Claim the cleanup manually, or release its completed Worker token.
    pub extern "C" fn close_effect(token: i32, disarm: i32) -> i32 {
        ffi_guard(0, || {
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let registration = table.effects.lock().remove(token);
                match registration {
                    Some(registration) if disarm != 0 => i32::from(registration.disarm()),
                    Some(_) => 1,
                    None => 0,
                }
            })
        })
    }

    /// Register one generation-owned listener in the Core EventStore.
    ///
    /// # Safety
    ///
    /// `name` must point to a readable, NUL-terminated UTF-8 string.
    pub unsafe extern "C" fn register_listener(id: i32, name: *const c_char, flags: i32) -> i32 {
        ffi_guard(0, || {
            // SAFETY: the Worker owns this non-null input until the call returns.
            let Some(name) = (unsafe { cstr_from_nullable(name) }).and_then(|s| s.to_str().ok())
            else {
                return 0;
            };
            WORKER_TABLE.with(|slot| {
            let Some(table) = slot.borrow().upgrade() else {
                return 0;
            };
            let Ok(context) = table.context(id) else {
                return 0;
            };
            let mut options = ListenerOptions::default();
            if flags & 1 != 0 {
                options = options.prepend();
            }
            if flags & 2 != 0 {
                options = options.global();
            }
            if flags & 4 != 0 {
                options = options.once();
            }
            let Some(token) = cordis_core::__internal::fetch_checked_add_one_i32(
                &NEXT_LISTENER,
                Ordering::Relaxed,
            ) else {
                return 0;
            };
            let registration = context.on_dynamic_named::<BunNamedEvent, _, _, _, _, _, _>(
                name.to_owned(),
                move |_, invoke| async move {
                    if invoke(token) == 0 {
                        Ok(None)
                    } else {
                        Err(std::io::Error::other("Bun listener failed"))
                    }
                },
                |_, _, _| async {
                    Err(std::io::Error::other(
                        "Bun listener requires Worker waterfall dispatch",
                    ))
                },
                options,
            );
            let Ok(registration) = registration else {
                return 0;
            };
            let retired = {
                let contexts = table.contexts.lock();
                if contexts.contains_key(&id) {
                    let mut listeners = table.listeners.lock();
                    listeners
                        .by_registration
                        .insert(registration.correlation_id(), token);
                    listeners.by_token.insert(token, (id, registration));
                    None
                } else {
                    Some(registration)
                }
            };
            if let Some(registration) = retired {
                let _ = registration.remove();
                return 0;
            }
            token
            })
        })
    }

    /// Resolve a Core listener position and return the epoch, length and token.
    ///
    /// # Safety
    ///
    /// `name` must point to a readable, NUL-terminated UTF-8 string.
    pub unsafe extern "C" fn listener_candidate(
        id: i32,
        name: *const c_char,
        epoch: u32,
        index: u32,
    ) -> *mut c_char {
        ffi_guard(std::ptr::null_mut(), || {
            // SAFETY: the Worker owns this non-null input until the call returns.
            let Some(name) = (unsafe { cstr_from_nullable(name) }).and_then(|s| s.to_str().ok())
            else {
                return std::ptr::null_mut();
            };
            WORKER_TABLE.with(|slot| {
                let candidate = (|| {
                    let table = slot.borrow().upgrade()?;
                    let context = table.context(id).ok()?;
                    let (epoch, length, listener) = context
                        .named_emit_candidate::<BunNamedEvent>(
                            name.to_owned(),
                            std::num::NonZeroU32::new(epoch),
                            index as usize,
                        )
                        .ok()??;
                    let token = *table.listeners.lock().by_registration.get(&listener)?;
                    CString::new(format!("[{epoch},{length},{token}]")).ok()
                })();
                candidate.map_or(std::ptr::null_mut(), CString::into_raw)
            })
        })
    }

    /// Resolve the exact Core registration by its foreign token.
    ///
    /// # Safety
    ///
    /// `name` must point to a readable, NUL-terminated UTF-8 string.
    pub unsafe extern "C" fn listener_is_registered(
        id: i32,
        name: *const c_char,
        token: i32,
    ) -> i32 {
        ffi_guard(0, || {
            // SAFETY: the Worker owns the non-null input until this call returns.
            let Some(name) = (unsafe { cstr_from_nullable(name) }).and_then(|s| s.to_str().ok())
            else {
                return 0;
            };
            WORKER_TABLE.with(|slot| {
                let registered = (|| {
                    let table = slot.borrow().upgrade()?;
                    let context = table.context(id).ok()?;
                    let listener = {
                        let listeners = table.listeners.lock();
                        let (owner, registration) = listeners.by_token.get(&token)?;
                        if *owner != id {
                            return None;
                        }
                        registration.correlation_id()
                    };
                    context
                        .named_listener_is_registered::<BunNamedEvent>(name.to_owned(), &listener)
                        .ok()
                })();
                i32::from(registered == Some(true))
            })
        })
    }

    /// Drive Core's synchronous notification future on the owning Worker.
    ///
    /// # Safety
    ///
    /// Both strings must be valid NUL-terminated UTF-8 for this call. The
    /// callback must be callable on this thread until the call returns.
    pub unsafe extern "C" fn emit(
        id: i32,
        name: *const c_char,
        selection: *const c_char,
        invoke: Option<extern "C" fn(i32) -> i32>,
    ) -> i32 {
        ffi_guard(-1, || {
            let Some(invoke) = invoke else {
                return -1;
            };
            // SAFETY: the Worker owns both non-null input buffers until this call returns.
            let (Some(name), Some(selection)) = (unsafe {
                (cstr_from_nullable(name), cstr_from_nullable(selection))
            }) else {
                return -1;
            };
            let Ok(name) = name.to_str() else { return -1 };
            let Ok(selection) = serde_json::from_slice::<Option<Vec<i32>>>(selection.to_bytes())
            else {
                return -1;
            };
            let Some(table) = WORKER_TABLE.with(|slot| slot.borrow().upgrade()) else {
                return -1;
            };
            let Ok(context) = table.context(id) else {
                return -1;
            };
            let selected = selection.map(|tokens| {
                let listeners = table.listeners.lock();
                tokens
                    .into_iter()
                    .filter_map(|token| listeners.by_token.get(&token))
                    .map(|(_, entry)| entry.correlation_id())
                    .collect::<Vec<_>>()
            });
            let dispatch =
                context.emit_named::<BunNamedEvent>(name.to_owned(), invoke, selected.as_deref());
            let mut session = SyncDispatchSession::new(tokio::task::unconstrained(dispatch));
            match session.drive() {
                Ok(Ok(())) => 0,
                Ok(Err(_)) => 1,
                Err(_) => -1,
            }
        })
    }

    /// Withdraw a listener by claiming its exact Core registration.
    pub extern "C" fn remove_listener(token: i32) -> i32 {
        ffi_guard(0, || {
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let registration = {
                    let mut listeners = table.listeners.lock();
                    let registration = listeners.by_token.remove(&token);
                    if let Some((_, entry)) = &registration {
                        listeners.by_registration.remove(&entry.correlation_id());
                    }
                    registration
                };
                i32::from(registration.is_some_and(|(_, entry)| entry.remove()))
            })
        })
    }

    /// Sample Core-backed resources after the Worker detaches its callbacks.
    pub fn terminal_ledger(&self) -> serde_json::Value {
        let (effect_callbacks, effect_replies, effect_failures) = {
            let dispatch = self.effect_dispatch.lock();
            (
                usize::from(dispatch.wake.is_some()),
                dispatch.pending.len(),
                dispatch.failures,
            )
        };
        let event_registrations = {
            let listeners = self.listeners.lock();
            listeners
                .by_token
                .len()
                .max(listeners.by_registration.len())
        };
        serde_json::json!({
            "generationProjections": self.contexts.lock().len(),
            "serviceProjections": self.services.lock().len(),
            "effectRegistrations": self.effects.lock().by_token.len(),
            "effectDispatchCallbacks": effect_callbacks,
            "effectDispatchReplies": effect_replies,
            "effectCallbackFailures": effect_failures,
            "childHandles": self.children.lock().len(),
            "childReactivationCallbacks": usize::from(self.child_reactivation.lock().is_some()),
            "mixinRegistrations": self.mixins.lock().len(),
            "eventRegistrations": event_registrations,
        })
    }

    /// Count registered projections, including any generation in cleanup.
    pub fn live_count(&self) -> usize {
        self.contexts.lock().len()
    }
}

/// Host-owned lease for a single Core generation projection.
pub struct Projection {
    id: i32,
    owner: Arc<WorkerProjections>,
}

impl Projection {
    /// Identity to pass to the Worker dispatcher.
    pub fn id(&self) -> i32 {
        self.id
    }
}

impl Drop for Projection {
    fn drop(&mut self) {
        // Lock hierarchy: hold `contexts` while scanning and updating `fiber_ids`
        // so a concurrent `project_at` cannot interleave and lose its ID entry.
        let retired = {
            let mut contexts = self.owner.contexts.lock();
            let retired = contexts.remove(&self.id);
            if let Some(ref retired) = retired {
                let has_root_context = contexts.values().any(|c| {
                    c.fiber_id == retired.root_fiber_id || c.root_fiber_id == retired.root_fiber_id
                });
                let has_root_children = self
                    .owner
                    .children
                    .lock()
                    .values()
                    .any(|child| child.root == retired.root);
                if !has_root_context && !has_root_children {
                    self.owner
                        .registry
                        .lock()
                        .retain(|_, (r, _)| *r != retired.root);
                    self.owner
                        .realms
                        .lock()
                        .retain(|(r, _), _| *r != retired.root);
                }
                let root_still_pinned = has_root_context
                    || has_root_children
                    || self
                        .owner
                        .registry
                        .lock()
                        .values()
                        .any(|(r, _)| *r == retired.root)
                    || self
                        .owner
                        .realms
                        .lock()
                        .keys()
                        .any(|(r, _)| *r == retired.root);
                let keep_fiber = contexts.values().any(|c| {
                    c.fiber_id == retired.fiber_id || c.root_fiber_id == retired.fiber_id
                }) || (retired.fiber_id == retired.root_fiber_id && root_still_pinned);
                let mut ids = self.owner.fiber_ids.lock();
                if !keep_fiber {
                    ids.remove(&retired.fiber_id);
                }
                if !root_still_pinned && retired.root_fiber_id != retired.fiber_id {
                    ids.remove(&retired.root_fiber_id);
                }
            }
            retired
        };
        self.owner
            .mixins
            .lock()
            .retain(|_, (owner, _)| *owner != self.id);
        {
            let mut listeners = self.owner.listeners.lock();
            let ListenerIndex {
                by_token,
                by_registration,
            } = &mut *listeners;
            by_token.retain(|_, (owner, entry)| {
                if *owner != self.id {
                    true
                } else {
                    by_registration.remove(&entry.correlation_id());
                    false
                }
            });
        }
        if let Some(retired) = retired {
            self.owner
                .effects
                .lock()
                .retire_projection(self.id, retired.uid);
            drop(retired);
        }
        self.owner
            .services
            .lock()
            .retain(|_, (owner, _)| *owner != self.id);
    }
}

/// The Core contract for a value confined to the embedded Bun Worker.
pub fn service_contract() -> ExecutorLocalContract {
    ExecutorLocalContract::new(
        "cordis-js-bun",
        "cordis-js-4.0.0-rc.13-host-v1",
        "exact-domain-value",
    )
}

struct BunNamedEvent;

impl Event for BunNamedEvent {
    const NAME: &'static str = "bun-js";
    const TRANSIENT_NAMED_CONTRACT: bool = true;
    type Args = extern "C" fn(i32) -> i32;
    type Output = ();
}

#[cfg(test)]
mod effect_index_tests {
    use super::*;

    #[tokio::test]
    async fn fiber_drain_keeps_new_work_in_reverse_order_and_leaves_other_fibers() {
        let table = Arc::new(WorkerProjections::default());
        let root = cordis_core::Context::new();
        let order = Arc::new(Mutex::new(Vec::new()));
        let push = |token| {
            let order = order.clone();
            root.effect_sync(move || order.lock().push(token)).unwrap()
        };
        let first = push(1);
        let other = push(2);
        let incoming = push(4);
        let last = {
            let table = table.clone();
            let order = order.clone();
            root.effect_sync(move || {
                order.lock().push(3);
                table.effects.lock().insert(4, 1, 1, incoming);
            })
            .unwrap()
        };
        {
            let mut effects = table.effects.lock();
            effects.insert(1, 1, 1, first);
            effects.insert(2, 2, 2, other);
            effects.insert(3, 1, 1, last);
        }
        assert!(table.drain_effects_matching(Some(1), &[]).await.is_empty());
        assert_eq!(*order.lock(), [3, 4, 1]);
        assert!(table.drain_effects(&[]).await.is_empty());
        assert_eq!(*order.lock(), [3, 4, 1, 2]);

        #[derive(Clone)]
        struct CaptureExec(Arc<Mutex<Vec<ForeignContext>>>);

        struct CaptureInst(Arc<Mutex<Vec<ForeignContext>>>);

        impl crate::ForeignInstance for CaptureInst {
            type Error = std::io::Error;

            fn activate<'a>(
                &'a mut self,
                context: ForeignContext,
            ) -> crate::ExecutorFuture<'a, Result<(), Self::Error>> {
                self.0.lock().push(context);
                Box::pin(async { Ok(()) })
            }

            fn close(self) -> crate::ExecutorFuture<'static, Result<(), Self::Error>> {
                Box::pin(async { Ok(()) })
            }
        }

        impl crate::PluginExecutor for CaptureExec {
            type Config = ();
            type Definition = ();
            type Instance = CaptureInst;
            type Error = std::io::Error;

            fn prepare(&self, (): ()) -> Result<(), Self::Error> {
                Ok(())
            }

            fn instantiate<'a>(
                &'a self,
                (): (),
            ) -> crate::ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
                let slot = Arc::clone(&self.0);
                Box::pin(async move { Ok(CaptureInst(slot)) })
            }
        }

        extern "C" fn noop_effect_wake(_: i32) {}

        let captured = Arc::new(Mutex::new(Vec::new()));
        let exec = Arc::new(CaptureExec(Arc::clone(&captured)));
        let plug_a = crate::ForeignPlugin::new("bun/cas-a", Arc::clone(&exec));
        let def_a = cordis_core::Plugin::prepare(&plug_a, ()).unwrap();
        let h1 = root
            .spawn(cordis_core::PreparedPlugin::from_input(plug_a, def_a))
            .await
            .unwrap();
        let plug_b = crate::ForeignPlugin::new("bun/cas-b", exec);
        let def_b = cordis_core::Plugin::prepare(&plug_b, ()).unwrap();
        let h2 = root
            .spawn(cordis_core::PreparedPlugin::from_input(plug_b, def_b))
            .await
            .unwrap();
        let mut fcs = captured.lock().drain(..).collect::<Vec<_>>();
        let fc2 = fcs.pop().unwrap();
        let fc1 = fcs.pop().unwrap();

        std::thread::spawn(move || {
            let worker = Arc::new(WorkerProjections::default());
            worker.bind_current_worker().expect("bind worker thread");

            let p1 = worker.project(fc1).expect("first projection");
            let p2 = worker.project(fc2).expect("second projection");
            assert!(p1.id() >= 1);
            assert_eq!(p2.id(), p1.id() + 1);

            let root_uid = worker.contexts.lock()[&p1.id()].root;
            let reg1 = WorkerProjections::new_registry_identity(root_uid);
            let reg2 = WorkerProjections::new_registry_identity(root_uid);
            assert!(reg1 >= 1);
            assert_eq!(reg2, reg1 + 1);

            worker.effect_dispatch.lock().wake = Some(noop_effect_wake);
            let eff1 = WorkerProjections::open_effect(p1.id());
            let eff2 = WorkerProjections::open_effect(p1.id());
            assert!(eff1 >= 1);
            assert_eq!(eff2, eff1 + 1);
            assert!(worker.effects.lock().remove(eff1).unwrap().disarm());
            assert!(worker.effects.lock().remove(eff2).unwrap().disarm());

            let lis1 =
                unsafe { WorkerProjections::register_listener(p1.id(), c"bun.cas.ev".as_ptr(), 0) };
            let lis2 =
                unsafe { WorkerProjections::register_listener(p1.id(), c"bun.cas.ev".as_ptr(), 0) };
            assert!(lis1 >= 1);
            assert_eq!(lis2, lis1 + 1);

            let mixin_raw = unsafe {
                WorkerProjections::register_mixin(
                    p1.id(),
                    cr#"["bun.mixin.src",[["bun.mixin.dst","bun.mixin.src"]]]"#.as_ptr(),
                )
            };
            assert!(!mixin_raw.is_null());
            let mixin_json = unsafe { CString::from_raw(mixin_raw) }
                .into_string()
                .expect("utf8 mixin json");
            let parsed: serde_json::Value =
                serde_json::from_str(&mixin_json).expect("valid mixin json");
            assert!(parsed["token"].as_i64().unwrap_or(0) >= 1);

            worker.interrupt();
            let fenced_child = unsafe {
                WorkerProjections::start_child(
                    p1.id(),
                    reg1,
                    cr#"["fenced-child",[],{}]"#.as_ptr(),
                )
            };
            assert_eq!(fenced_child, 0);
        })
        .join()
        .expect("worker projection CAS thread");

        h1.dispose().await.unwrap();
        h2.dispose().await.unwrap();
    }
}
