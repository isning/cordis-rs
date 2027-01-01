use super::child::{self, ActivationStatus, BunChild, ChildAdmissionWaiter, ChildExecutor};
use cordis_core::__internal::{
    ForeignRegistryIdentity, WeakServiceRealm, downgrade_service_realm,
    fresh_foreign_registry_identity,
};
use cordis_core::effect::EffectRegistration;
use cordis_core::event::{ListenerRegistration, ListenerRegistrationId};
use cordis_core::service::{
    ExecutorLocalContract, ExecutorLocalLookupError, ExecutorLocalPublishError,
    ExecutorLocalSetError, ExecutorLocalValue, ServiceName,
};
use cordis_core::sync_dispatch::SyncDispatchSession;
use cordis_core::{Event, FiberId, FiberState, Service};
use cordis_foreign::{
    ForeignContext, ForeignHandleError, ForeignMixinError, ForeignMixinRegistration, ForeignPlugin,
};
use cordis_plugin_abi::c_abi_v1::{
    LISTENER_FLAG_GLOBAL, LISTENER_FLAG_ONCE, LISTENER_FLAG_PREPEND,
};
use cordis_plugin_abi::ffi_util::{bounded_cstr_bytes, ffi_guard, positive_ffi_u32};
use cordis_plugin_abi::v1::BoundaryLimits;
use parking_lot::Mutex;
use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet};
use std::ffi::{CString, c_char};
use std::num::NonZeroU32;
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::thread::{self, ThreadId};
use tokio::sync::oneshot;

const MAX_FFI_NAME_BYTES: usize = BoundaryLimits::DEFAULT.max_error_message_bytes;
const MAX_FFI_JSON_BYTES: usize = BoundaryLimits::DEFAULT.max_payload_bytes;
const MIN_REALM_SWEEP_LEN: usize = 16;
const KNOWN_LISTENER_FLAGS: i32 =
    (LISTENER_FLAG_GLOBAL | LISTENER_FLAG_PREPEND | LISTENER_FLAG_ONCE) as i32;

/// Unsigned wire tag returned in the high 32 bits of [`WorkerProjections::lookup_service`].
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BunServiceLookupTag {
    /// Service is not currently published (or provider is inactive under `strict != 0`).
    Unavailable = 0,
    /// Service resolved to a live Worker-local token in the low 32 bits.
    Found = 1,
    /// Invalid input, stale caller projection, or contract mismatch.
    Error = 2,
}

/// Unsigned status returned by [`WorkerProjections::provide_service`].
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BunServicePublishStatus {
    /// Publication committed in Core and bound in the Worker table.
    Ok = 0,
    /// Service name is already published in the target realm.
    DuplicatePublication = 1,
    /// Existing slot carries an incompatible contract.
    ContractMismatch = 2,
    /// Projection is stale/retired or FFI arguments are invalid.
    StaleOrInvalid = 3,
    /// Unexpected Core publication failure.
    Error = 4,
}

/// Unsigned status returned by [`WorkerProjections::set_service`].
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BunServiceSetStatus {
    /// Service value replaced atomically in Core and Worker table.
    Ok = 0,
    /// Service has not been provided yet.
    Unavailable = 1,
    /// Service is owned by a different Fiber.
    ForeignProvider = 2,
    /// Existing slot carries an incompatible contract.
    ContractMismatch = 3,
    /// Projection is stale/retired or FFI arguments are invalid.
    StaleOrInvalid = 4,
    /// Unexpected Core replacement failure.
    Error = 5,
}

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
unsafe fn bounded_utf8<'a>(ptr: *const c_char, max_len: usize) -> Option<&'a str> {
    // SAFETY: Caller upholds bounded C-string readability up to NUL or `max_len + 1`.
    let bytes = unsafe { bounded_cstr_bytes(ptr, max_len) }.ok()?;
    std::str::from_utf8(bytes).ok()
}

#[inline]
unsafe fn bounded_json_bytes<'a>(ptr: *const c_char) -> Option<&'a [u8]> {
    // SAFETY: Caller upholds bounded C-string readability up to NUL or `MAX_FFI_JSON_BYTES + 1`.
    let bytes = unsafe { bounded_cstr_bytes(ptr, MAX_FFI_JSON_BYTES) }.ok()?;
    BoundaryLimits::validate_json_nesting_depth(bytes, BoundaryLimits::DEFAULT.max_nesting_depth)
        .is_ok()
        .then_some(bytes)
}

#[inline]
const fn pack_service_lookup(tag: BunServiceLookupTag, token: u32) -> u64 {
    ((tag as u64) << 32) | (token as u64)
}

struct FiberIdTable {
    map: HashMap<FiberId, u32>,
    ref_counts: HashMap<FiberId, usize>,
    next_id: Option<NonZeroU32>,
}

impl Default for FiberIdTable {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            ref_counts: HashMap::new(),
            next_id: Some(NonZeroU32::MIN),
        }
    }
}

impl FiberIdTable {
    fn get(&self, fiber: &FiberId) -> Option<u32> {
        self.map.get(fiber).copied()
    }

    fn needed_ids(&self, root: &FiberId, fiber: &FiberId) -> usize {
        let has_root = self.map.contains_key(root);
        let has_fiber = self.map.contains_key(fiber);
        match (has_root, has_fiber) {
            (true, true) => 0,
            (false, false) if root == fiber => 1,
            (false, false) => 2,
            (false, true) | (true, false) => 1,
        }
    }

    /// Read-only capacity check guaranteeing a subsequent [`Self::identify_pair`]
    /// succeeds without mutating `next_id` or `map`.
    fn ensure_pair_capacity(&self, root: &FiberId, fiber: &FiberId) -> Result<(), ProjectionError> {
        match self.needed_ids(root, fiber) {
            0 => Ok(()),
            1 => {
                let _ = self.next_id.ok_or(ProjectionError::Exhausted)?;
                Ok(())
            }
            2 => {
                let id1 = self.next_id.ok_or(ProjectionError::Exhausted)?;
                let _ = id1.checked_add(1).ok_or(ProjectionError::Exhausted)?;
                Ok(())
            }
            _ => unreachable!(),
        }
    }

    /// Atomically resolves or assigns monotonically increasing non-zero IDs for
    /// `(root, fiber)` and increments per-`FiberId` reference counts.
    fn identify_pair(
        &mut self,
        root: &FiberId,
        fiber: &FiberId,
    ) -> Result<(u32, u32), ProjectionError> {
        let existing_root = self.map.get(root).copied();
        let existing_fiber = self.map.get(fiber).copied();
        let same = root == fiber;
        let needed = self.needed_ids(root, fiber);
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
        *self.ref_counts.entry(root.clone()).or_insert(0) += 1;
        if !same {
            *self.ref_counts.entry(fiber.clone()).or_insert(0) += 1;
        }
        Ok((root_id, fiber_id))
    }

    fn release_pair(&mut self, root: &FiberId, fiber: &FiberId, root_still_pinned: bool) {
        let same = root == fiber;
        if !same && let Some(cnt) = self.ref_counts.get_mut(fiber) {
            *cnt = cnt.saturating_sub(1);
            if *cnt == 0 {
                self.ref_counts.remove(fiber);
                self.map.remove(fiber);
            }
        }
        if let Some(cnt) = self.ref_counts.get_mut(root) {
            *cnt = cnt.saturating_sub(1);
            if *cnt == 0 {
                self.ref_counts.remove(root);
                if !root_still_pinned {
                    self.map.remove(root);
                }
            }
        }
    }

    fn prune_unreferenced_root(&mut self, root: &FiberId) {
        if !self.ref_counts.contains_key(root) {
            self.map.remove(root);
        }
    }
}

#[derive(Default)]
struct ContextTable {
    by_id: HashMap<i32, ProjectedContext>,
    by_root: HashMap<u32, (FiberId, BTreeSet<i32>)>,
}

#[derive(Default)]
struct ChildrenTable {
    by_id: HashMap<i32, Arc<BunChild>>,
    by_root: HashMap<u32, HashSet<i32>>,
}

#[derive(Default)]
struct RegistryTable {
    by_token: HashMap<i32, (u32, ForeignRegistryIdentity)>,
    by_root: HashMap<u32, HashMap<i32, ForeignRegistryIdentity>>,
}

impl RegistryTable {
    fn insert(&mut self, token: i32, root: u32, identity: ForeignRegistryIdentity) {
        self.by_token.insert(token, (root, identity));
        self.by_root
            .entry(root)
            .or_default()
            .insert(token, identity);
    }

    fn remove_token(&mut self, token: i32) -> Option<(u32, ForeignRegistryIdentity)> {
        let (root, identity) = self.by_token.remove(&token)?;
        if let Some(bucket) = self.by_root.get_mut(&root) {
            bucket.remove(&token);
            if bucket.is_empty() {
                self.by_root.remove(&root);
            }
        }
        Some((root, identity))
    }

    fn remove_root(&mut self, root: u32) {
        if let Some(bucket) = self.by_root.remove(&root) {
            for token in bucket.keys() {
                self.by_token.remove(token);
            }
        }
    }

    fn contains_root(&self, root: u32) -> bool {
        self.by_root.get(&root).is_some_and(|b| !b.is_empty())
    }
}

struct RealmsTable {
    by_root: HashMap<u32, HashMap<String, WeakServiceRealm>>,
    total_len: usize,
    next_sweep_len: usize,
}

impl Default for RealmsTable {
    fn default() -> Self {
        Self {
            by_root: HashMap::new(),
            total_len: 0,
            next_sweep_len: MIN_REALM_SWEEP_LEN,
        }
    }
}

impl RealmsTable {
    fn maybe_sweep(&mut self) {
        if self.total_len < self.next_sweep_len {
            return;
        }
        let mut live = 0usize;
        self.by_root.retain(|_, bucket| {
            bucket.retain(|_, realm| realm.upgrade().is_some());
            live += bucket.len();
            !bucket.is_empty()
        });
        self.total_len = live;
        self.next_sweep_len = live.saturating_mul(2).max(MIN_REALM_SWEEP_LEN);
    }

    fn get(&self, root: u32, token: &str) -> Option<cordis_core::ServiceRealm> {
        self.by_root.get(&root)?.get(token)?.upgrade()
    }

    fn insert(&mut self, root: u32, token: String, realm: WeakServiceRealm) {
        let bucket = self.by_root.entry(root).or_default();
        if bucket.insert(token, realm).is_none() {
            self.total_len += 1;
        }
    }

    fn remove_root(&mut self, root: u32) {
        if let Some(bucket) = self.by_root.remove(&root) {
            self.total_len = self.total_len.saturating_sub(bucket.len());
        }
    }

    fn contains_root(&self, root: u32) -> bool {
        self.by_root.get(&root).is_some_and(|b| !b.is_empty())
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
    contexts: Mutex<ContextTable>,
    fiber_ids: Mutex<FiberIdTable>,
    services: Mutex<HashMap<ExecutorLocalValue, (i32, NonZeroU32)>>,
    effect_dispatch: Mutex<EffectDispatch>,
    effects: Mutex<EffectIndex>,
    children: Mutex<ChildrenTable>,
    children_by_fiber: Mutex<HashMap<FiberId, i32>>,
    child_reactivation: Mutex<Option<extern "C" fn(u8, u32)>>,
    realms: Mutex<RealmsTable>,
    registry: Mutex<RegistryTable>,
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
    cancelled: std::collections::HashSet<i32>,
    failures: usize,
}

impl EffectDispatch {
    fn detach(&mut self) {
        self.wake = None;
        self.pending.clear();
        self.cancelled.clear();
    }
}

/// Cancellation-safe RAII guard removing an in-flight Effect token from
/// `EffectDispatch::pending` if the drain future is cancelled or dropped before
/// [`WorkerProjections::settle_effect`] claims the slot.
struct PendingEffectGuard<'a> {
    table: &'a WorkerProjections,
    token: i32,
    completed: bool,
}

impl Drop for PendingEffectGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.table
                .effect_dispatch
                .lock()
                .pending
                .remove(&self.token);
        }
    }
}

struct ProjectedContext {
    context: ForeignContext,
    root_fiber_id: FiberId,
    fiber_id: FiberId,
    root: u32,
    uid: u32,
    mixins: HashSet<i32>,
    listeners: HashSet<i32>,
    services: HashSet<ExecutorLocalValue>,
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

    fn prepare_projected_context(
        &self,
        context: &ForeignContext,
    ) -> Result<(FiberId, FiberId), ProjectionError> {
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
        Ok((fiber.root_fiber_id().clone(), fiber.fiber_id().clone()))
    }

    /// Publish a generation projection until the lease is dropped.
    ///
    /// Pre-checks execution-domain binding, generation liveness, and `FiberId`
    /// table capacity before committing `NEXT_PROJECTION` so rejected attempts
    /// burn zero monotonic identifiers.
    pub fn project(
        self: &Arc<Self>,
        context: ForeignContext,
    ) -> Result<Projection, ProjectionError> {
        let (root_fiber_id, fiber_id) = self.prepare_projected_context(&context)?;
        // Lock hierarchy: always acquire `contexts` before `fiber_ids`.
        let mut contexts = self.contexts.lock();
        let mut fiber_ids = self.fiber_ids.lock();
        fiber_ids.ensure_pair_capacity(&root_fiber_id, &fiber_id)?;
        let id =
            cordis_core::__internal::fetch_checked_add_one_i32(&NEXT_PROJECTION, Ordering::Relaxed)
                .ok_or(ProjectionError::Exhausted)?;
        let (root, uid) = fiber_ids.identify_pair(&root_fiber_id, &fiber_id)?;
        drop(fiber_ids);
        Self::insert_projected_context(
            &mut contexts,
            id,
            context,
            root_fiber_id,
            fiber_id,
            root,
            uid,
        );
        drop(contexts);
        Ok(Projection {
            id,
            owner: self.clone(),
        })
    }

    pub(super) fn project_at(
        self: &Arc<Self>,
        id: i32,
        context: ForeignContext,
    ) -> Result<Projection, ProjectionError> {
        let (root_fiber_id, fiber_id) = self.prepare_projected_context(&context)?;
        let mut contexts = self.contexts.lock();
        let (root, uid) = self
            .fiber_ids
            .lock()
            .identify_pair(&root_fiber_id, &fiber_id)?;
        Self::insert_projected_context(
            &mut contexts,
            id,
            context,
            root_fiber_id,
            fiber_id,
            root,
            uid,
        );
        drop(contexts);
        Ok(Projection {
            id,
            owner: self.clone(),
        })
    }

    fn insert_projected_context(
        contexts: &mut ContextTable,
        id: i32,
        context: ForeignContext,
        root_fiber_id: FiberId,
        fiber_id: FiberId,
        root: u32,
        uid: u32,
    ) {
        contexts
            .by_root
            .entry(root)
            .or_insert_with(|| (root_fiber_id.clone(), BTreeSet::new()))
            .1
            .insert(id);
        contexts.by_id.insert(
            id,
            ProjectedContext {
                context,
                root_fiber_id,
                fiber_id,
                root,
                uid,
                mixins: HashSet::new(),
                listeners: HashSet::new(),
                services: HashSet::new(),
            },
        );
    }

    /// Fetch the exact Context for a host operation on the owning Worker.
    pub fn context(&self, id: i32) -> Result<ForeignContext, ProjectionError> {
        if self.worker.get() != Some(&thread::current().id()) {
            return Err(ProjectionError::WrongWorker);
        }
        if positive_ffi_u32(id).is_none() {
            return Err(ProjectionError::Unavailable(id));
        }
        let context = self
            .contexts
            .lock()
            .by_id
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
        let entry = contexts
            .by_id
            .get(&id)
            .ok_or(ProjectionError::Unavailable(id))?;
        let state = Self::encode_fiber_state(fiber.state());
        Ok(serde_json::json!({
            "name": fiber.name(),
            "state": state,
            "root": entry.root,
            "uid": entry.uid,
        }))
    }

    pub(super) fn encode_fiber_state(state: FiberState) -> i32 {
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
            Some(FiberState::Failed) => Self::encode_fiber_state(FiberState::Failed),
            Some(FiberState::Disposed) => Self::encode_fiber_state(FiberState::Disposed),
            _ => Self::encode_fiber_state(FiberState::Pending),
        }
    }

    /// Read the facade state code without allocating a metadata object.
    pub extern "C" fn read_fiber_state(id: i32) -> i32 {
        ffi_guard(4, || {
            if positive_ffi_u32(id).is_none() {
                return 4;
            }
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 4;
                };
                if let Ok(context) = table.context(id)
                    && let Ok(fiber) = context.fiber_projection()
                {
                    return Self::encode_fiber_state(fiber.state());
                }
                let child = table.children.lock().by_id.get(&id).cloned();
                child.as_deref().map_or(4, Self::pending_child_state)
            })
        })
    }

    /// Resolve a typed Service through Core on the owning Worker.
    pub fn try_service<S: Service>(&self, id: i32) -> Result<Arc<S>, ProjectionError> {
        Ok(self.context(id)?.try_service::<S>()?)
    }

    fn find_root_anchor(&self, root: u32) -> i32 {
        if root == 0 {
            return 0;
        }
        let contexts = self.contexts.lock();
        let Some((_, ids)) = contexts.by_root.get(&root) else {
            return 0;
        };
        ids.iter()
            .copied()
            .find(|id| {
                contexts
                    .by_id
                    .get(id)
                    .is_some_and(|entry| entry.context.validate().is_ok())
            })
            .unwrap_or(0)
    }

    /// Find a live generation that can admit an unscoped root notification.
    pub extern "C" fn root_event_anchor(root: u32) -> i32 {
        ffi_guard(0, || {
            WORKER_TABLE.with(|slot| {
                slot.borrow()
                    .upgrade()
                    .map_or(0, |table| table.find_root_anchor(root))
            })
        })
    }

    /// Check the exact live generation without materializing Fiber metadata.
    pub extern "C" fn validate_generation(id: i32) -> i32 {
        ffi_guard(0, || {
            if positive_ffi_u32(id).is_none() {
                return 0;
            }
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                i32::from(table.context(id).is_ok())
            })
        })
    }

    /// FFI entrypoint for the owning Worker's Cordis facade. A null pointer
    /// means the generation is unavailable to this Worker.
    pub extern "C" fn read_fiber_metadata(id: i32) -> *mut c_char {
        ffi_guard(std::ptr::null_mut(), || {
            if positive_ffi_u32(id).is_none() {
                return std::ptr::null_mut();
            }
            WORKER_TABLE.with(|slot| {
                slot.borrow()
                    .upgrade()
                    .and_then(|table| {
                        table.fiber_metadata(id).ok().or_else(|| {
                            let child = table.children.lock().by_id.get(&id).cloned()?;
                            let state = Self::pending_child_state(&child);
                            Some(serde_json::json!({
                                "name": child.name,
                                "root": child.root,
                                "state": state,
                                "uid": 0
                            }))
                        })
                    })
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
            if positive_ffi_u32(parent).is_none() || positive_ffi_u32(registry).is_none() {
                return 0;
            }
            // SAFETY: non-null input is bounded-scanned for the duration of this call.
            let Some(input_bytes) = (unsafe { bounded_json_bytes(input) }) else {
                return 0;
            };
            let Ok((name, names, realm_keys)) =
                serde_json::from_slice::<(String, Vec<String>, HashMap<String, String>)>(
                    input_bytes,
                )
            else {
                return 0;
            };
            let Some(table) = WORKER_TABLE.with(|slot| slot.borrow().upgrade()) else {
                return 0;
            };
            if table.interrupted.load(Ordering::Acquire) {
                return 0;
            }
            let Ok(context) = table.context(parent) else {
                return 0;
            };
            let Some(root) = table
                .contexts
                .lock()
                .by_id
                .get(&parent)
                .map(|entry| entry.root)
            else {
                return 0;
            };
            let Some((_, identity)) = table
                .registry
                .lock()
                .by_token
                .get(&registry)
                .filter(|(owner, _)| *owner == root)
                .copied()
            else {
                return 0;
            };
            let mut realms = Vec::with_capacity(realm_keys.len());
            {
                let mut registered = table.realms.lock();
                registered.maybe_sweep();
                for (svc_name, token) in realm_keys {
                    let realm = match registered.get(root, &token) {
                        Some(existing) => existing,
                        None => {
                            let Ok(realm) = context.new_service_realm() else {
                                return 0;
                            };
                            registered.insert(root, token, downgrade_service_realm(&realm));
                            realm
                        }
                    };
                    realms.push((svc_name, realm));
                }
            }
            let (id, child, executor) = {
                let mut children = table.children.lock();
                if table.interrupted.load(Ordering::Acquire) {
                    return 0;
                }
                let Some(id) = cordis_core::__internal::fetch_checked_add_one_i32(
                    &NEXT_PROJECTION,
                    Ordering::Relaxed,
                ) else {
                    return 0;
                };
                let child = Arc::new(BunChild::new(id, name, root));
                let executor = Arc::new(ChildExecutor {
                    table: Arc::downgrade(&table),
                    child: child.clone(),
                    id,
                });
                children.by_id.insert(id, child.clone());
                children.by_root.entry(root).or_default().insert(id);
                (id, child, executor)
            };
            let table_weak = Arc::downgrade(&table);
            cordis_core::__internal::detach_completion(async move {
                match child::admit(context, executor, identity, names, realms).await {
                    Ok(handle) => {
                        if let Some(fiber_id) = child.publish_handle(id, handle)
                            && let Some(table) = table_weak.upgrade()
                        {
                            let children = table.children.lock();
                            if children.by_id.contains_key(&id) {
                                table.children_by_fiber.lock().insert(fiber_id, id);
                            }
                        }
                    }
                    Err(_) => child.settle_admission(id, ActivationStatus::Failed, None),
                }
                child.handle_changed.notify_waiters();
            });
            id
        })
    }

    /// Wait for Core admission without polling or blocking the Bun Worker.
    ///
    /// Returns `((tag as u64) << 32) | (projection_id as u64)`.
    pub extern "C" fn wait_child(id: i32, waiter: Option<ChildAdmissionWaiter>) -> u64 {
        ffi_guard(ActivationStatus::Failed.pack_wire(), || {
            if positive_ffi_u32(id).is_none() {
                return ActivationStatus::Failed.pack_wire();
            }
            let Some(waiter) = waiter else {
                return ActivationStatus::Failed.pack_wire();
            };
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return ActivationStatus::Failed.pack_wire();
                };
                let child = table.children.lock().by_id.get(&id).cloned();
                child.map_or(ActivationStatus::Failed.pack_wire(), |c| c.wait(waiter))
            })
        })
    }

    /// Acknowledge the result of the guest's child apply.
    pub extern "C" fn finish_child(id: i32, succeeded: i32) -> i32 {
        ffi_guard(0, || {
            if positive_ffi_u32(id).is_none() {
                return 0;
            }
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let child = table.children.lock().by_id.get(&id).cloned();
                i32::from(child.is_some_and(|child| child.finish(succeeded != 0)))
            })
        })
    }

    /// Wait for the Core Fiber to publish its initial settlement.
    pub extern "C" fn ready_child(id: i32, waiter: Option<extern "C" fn(i32, i32)>) -> i32 {
        ffi_guard(0, || {
            if positive_ffi_u32(id).is_none() {
                return 0;
            }
            let Some(waiter) = waiter else {
                return 0;
            };
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let child = {
                    let children = table.children.lock();
                    let Some(child) = children.by_id.get(&id) else {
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
            if positive_ffi_u32(id).is_none() {
                return 0;
            }
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let Some(child) = table.children.lock().by_id.get(&id).cloned() else {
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
            if positive_ffi_u32(id).is_none() {
                return 0;
            }
            let Some(waiter) = waiter else {
                return 0;
            };
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let child = {
                    let children = table.children.lock();
                    let Some(child) = children.by_id.get(&id) else {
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
                            let removed = {
                                let mut children = table.children.lock();
                                let entry = children.by_id.remove(&id);
                                if let Some(ref removed_child) = entry {
                                    if let Some(bucket) =
                                        children.by_root.get_mut(&removed_child.root)
                                    {
                                        bucket.remove(&id);
                                        if bucket.is_empty() {
                                            children.by_root.remove(&removed_child.root);
                                        }
                                    }
                                    if let Some(ref handle) = *removed_child.handle.lock() {
                                        table.children_by_fiber.lock().remove(&handle.id());
                                    }
                                }
                                entry
                            };
                            if let Some(removed_child) = removed {
                                table.maybe_reap_unpinned_root(removed_child.root);
                                if !table.interrupted.load(Ordering::Acquire) {
                                    child.settle_disposal(id, true);
                                }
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

    fn maybe_reap_unpinned_root(&self, root: u32) {
        let contexts = self.contexts.lock();
        if contexts.by_root.contains_key(&root) {
            return;
        }
        if self.children.lock().by_root.contains_key(&root) {
            return;
        }
        self.registry.lock().remove_root(root);
        self.realms.lock().remove_root(root);
        let mut ids = self.fiber_ids.lock();
        let dead_roots: Vec<_> = ids
            .map
            .iter()
            .filter(|&(_, uid)| *uid == root)
            .map(|(fid, _)| fid.clone())
            .collect();
        for fid in dead_roots {
            ids.prune_unreferenced_root(&fid);
        }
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
            if root == 0 || positive_ffi_u32(source).is_none() || positive_ffi_u32(target).is_none()
            {
                return 0;
            }
            // SAFETY: non-null payload is bounded-scanned for the duration of this call.
            let Some(payload_bytes) = (unsafe { bounded_json_bytes(payload) }) else {
                return 0;
            };
            let Ok((ids, names)) = serde_json::from_slice::<(Vec<i32>, Vec<String>)>(payload_bytes)
            else {
                return 0;
            };
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let Ok(context) = table.context(table.find_root_anchor(root)) else {
                    return 0;
                };
                let (source, identity) = {
                    let registry = table.registry.lock();
                    match (
                        registry.by_token.get(&source),
                        registry.by_token.get(&target),
                    ) {
                        (Some(&(source_root, source)), Some(&(target_root, identity)))
                            if source_root == root && target_root == root =>
                        {
                            (source, identity)
                        }
                        _ => return 0,
                    }
                };
                let mut unique = HashSet::with_capacity(ids.len());
                let Some(children) = ({
                    let registered = table.children.lock();
                    ids.iter()
                        .map(|id| {
                            if positive_ffi_u32(*id).is_none() || !unique.insert(*id) {
                                return None;
                            }
                            registered
                                .by_id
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
                let Some((handles, prev_statuses)) = BunChild::reserve_replacements(&children)
                else {
                    return 0;
                };
                if context.replace_registry_alias(source, identity).is_err() {
                    let missed = BunChild::cancel_replacements(&children, &prev_statuses);
                    for (missed_id, missed_child) in missed {
                        let notified = positive_ffi_u32(missed_id)
                            .is_some_and(|uid| table.notify_child_reactivation(uid));
                        if !notified {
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

    /// Register the Worker callback for Core-driven child reactivation (`0`) and retirement (`1`).
    pub extern "C" fn configure_child_reactivation(wake: Option<extern "C" fn(u8, u32)>) -> i32 {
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

    pub(super) fn notify_child_reactivation(&self, id: NonZeroU32) -> bool {
        let wake = *self.child_reactivation.lock();
        if let Some(wake) = wake {
            wake(0, id.get());
            true
        } else {
            false
        }
    }

    pub(super) fn notify_child_retirement(&self, projection: NonZeroU32) {
        let wake = *self.child_reactivation.lock();
        if let Some(wake) = wake {
            wake(1, projection.get());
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
        let children = {
            let mut guard = self.children.lock();
            guard.by_root.clear();
            self.children_by_fiber.lock().clear();
            std::mem::take(&mut guard.by_id)
        };
        for child in children.values() {
            let _ = child.detach_waiter();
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
                if table.find_root_anchor(root) == 0 {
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
                    .insert(token, root, fresh_foreign_registry_identity());
                token
            })
        })
    }

    /// Check whether the Worker has an identity projection for this token.
    pub extern "C" fn has_registry_identity(token: i32) -> i32 {
        ffi_guard(0, || {
            if positive_ffi_u32(token).is_none() {
                return 0;
            }
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                i32::from(table.registry.lock().by_token.contains_key(&token))
            })
        })
    }

    /// Resolve alias forwarding through Core inside the requesting Runtime.
    pub extern "C" fn resolve_registry_identity(root: u32, token: i32) -> i32 {
        ffi_guard(0, || {
            if root == 0 || positive_ffi_u32(token).is_none() {
                return 0;
            }
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let Ok(context) = table.context(table.find_root_anchor(root)) else {
                    return 0;
                };
                let registry = table.registry.lock();
                let Some(&(owner, identity)) = registry.by_token.get(&token) else {
                    return 0;
                };
                if owner != root {
                    return 0;
                }
                let resolved = context.resolve_registry_identity(identity);
                registry
                    .by_root
                    .get(&root)
                    .and_then(|bucket| {
                        bucket
                            .iter()
                            .find_map(|(&candidate, &id)| (id == resolved).then_some(candidate))
                    })
                    .unwrap_or(0)
            })
        })
    }

    /// Install Runtime-local forwarding for future admissions of the source.
    pub extern "C" fn replace_registry_identity(root: u32, source: i32, target: i32) -> i32 {
        ffi_guard(0, || {
            if root == 0 || positive_ffi_u32(source).is_none() || positive_ffi_u32(target).is_none()
            {
                return 0;
            }
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let Ok(context) = table.context(table.find_root_anchor(root)) else {
                    return 0;
                };
                let registry = table.registry.lock();
                let (Some(&(source_root, source)), Some(&(target_root, target))) = (
                    registry.by_token.get(&source),
                    registry.by_token.get(&target),
                ) else {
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
        let Ok(context) = self.context(self.find_root_anchor(root)) else {
            return Vec::new();
        };
        let ids = context.registry_fiber_ids::<ForeignPlugin<ChildExecutor>>(identity);
        if ids.is_empty() {
            return Vec::new();
        }
        let by_fiber = self.children_by_fiber.lock();
        ids.iter()
            .filter_map(|fiber| by_fiber.get(fiber).copied())
            .collect()
    }

    fn registry_has_live_members(&self, root: u32, identity: ForeignRegistryIdentity) -> bool {
        let Ok(context) = self.context(self.find_root_anchor(root)) else {
            return false;
        };
        let ids = context.registry_fiber_ids::<ForeignPlugin<ChildExecutor>>(identity);
        if ids.is_empty() {
            return false;
        }
        let by_fiber = self.children_by_fiber.lock();
        ids.iter().any(|fiber| by_fiber.contains_key(fiber))
    }

    /// Encode the current Core Registry members for the Worker.
    pub extern "C" fn registry_fibers(token: i32) -> *mut c_char {
        ffi_guard(std::ptr::null_mut(), || {
            if positive_ffi_u32(token).is_none() {
                return std::ptr::null_mut();
            }
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return std::ptr::null_mut();
                };
                let Some((root, identity)) = table.registry.lock().by_token.get(&token).copied()
                else {
                    return std::ptr::null_mut();
                };
                CString::new(serde_json::json!(table.registry_members(root, identity)).to_string())
                    .map_or(std::ptr::null_mut(), CString::into_raw)
            })
        })
    }

    /// Zero-allocation scalar predicate reporting whether a Registry identity owns
    /// at least one live Core Fiber occurrence.
    pub extern "C" fn registry_identity_live(token: i32) -> i32 {
        ffi_guard(0, || {
            if positive_ffi_u32(token).is_none() {
                return 0;
            }
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let Some((root, identity)) = table.registry.lock().by_token.get(&token).copied()
                else {
                    return 0;
                };
                i32::from(table.registry_has_live_members(root, identity))
            })
        })
    }

    /// Count Registry allocations backed by a Core Fiber in this Runtime.
    pub extern "C" fn registry_size(root: u32) -> u32 {
        ffi_guard(0, || {
            if root == 0 {
                return 0;
            }
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let identities: Vec<_> = table
                    .registry
                    .lock()
                    .by_root
                    .get(&root)
                    .map(|bucket| bucket.values().copied().collect())
                    .unwrap_or_default();
                identities
                    .into_iter()
                    .filter(|identity| table.registry_has_live_members(root, *identity))
                    .count()
                    .try_into()
                    .unwrap_or(u32::MAX)
            })
        })
    }

    /// Release a token once Core retains neither an alias nor an occurrence,
    /// re-checking token ownership and member liveness under `registry` lock to
    /// eliminate split-lock TOCTOU races.
    pub extern "C" fn release_registry_identity(token: i32) -> i32 {
        ffi_guard(0, || {
            if positive_ffi_u32(token).is_none() {
                return 0;
            }
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let Some((root, identity)) = table.registry.lock().by_token.get(&token).copied()
                else {
                    return 0;
                };
                if table.registry_has_live_members(root, identity) {
                    return 0;
                }
                let anchor_ctx = table.context(table.find_root_anchor(root)).ok();
                if anchor_ctx
                    .as_ref()
                    .is_some_and(|ctx| ctx.registry_identity_referenced(identity))
                {
                    return 0;
                }
                let mut reg = table.registry.lock();
                if reg.by_token.get(&token) != Some(&(root, identity)) {
                    return 0;
                }
                if let Some(ref ctx) = anchor_ctx {
                    if ctx.registry_identity_referenced(identity) {
                        return 0;
                    }
                    let ids = ctx.registry_fiber_ids::<ForeignPlugin<ChildExecutor>>(identity);
                    if !ids.is_empty() {
                        let by_fiber = table.children_by_fiber.lock();
                        if ids.iter().any(|fid| by_fiber.contains_key(fid)) {
                            return 0;
                        }
                    }
                }
                i32::from(reg.remove_token(token).is_some())
            })
        })
    }

    /// Resolve a Service from a root Context's Core realm (`0` if absent).
    ///
    /// # Safety
    ///
    /// `name` must point to a readable, NUL-terminated UTF-8 string.
    pub unsafe extern "C" fn root_service(root: u32, name: *const c_char) -> u32 {
        ffi_guard(0, || {
            if root == 0 {
                return 0;
            }
            // SAFETY: non-null input is bounded-scanned until this call returns.
            let Some(name) = (unsafe { bounded_utf8(name, MAX_FFI_NAME_BYTES) }) else {
                return 0;
            };
            WORKER_TABLE
                .with(|slot| {
                    let table = slot.borrow().upgrade()?;
                    let context = table.context(table.find_root_anchor(root)).ok()?;
                    let bound = context
                        .capability()
                        .try_root_executor_local(&ServiceName::new(name), &service_contract())
                        .ok()?;
                    table
                        .services
                        .lock()
                        .get(&bound)
                        .map(|(_, token)| token.get())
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
            if positive_ffi_u32(id).is_none() {
                return std::ptr::null_mut();
            }
            // SAFETY: non-null input is bounded-scanned until this call returns.
            let Some(target) = (unsafe { bounded_utf8(target, MAX_FFI_NAME_BYTES) }) else {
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
    /// Returns `{"token": <i32>, "conflict": null}` on success or
    /// `{"token": null, "conflict": "<target>"}` on `TargetOccupied` without
    /// burning a monotonic mixin token.
    ///
    /// # Safety
    ///
    /// `input` must point to a readable, NUL-terminated JSON string.
    pub unsafe extern "C" fn register_mixin(id: i32, input: *const c_char) -> *mut c_char {
        ffi_guard(std::ptr::null_mut(), || {
            if positive_ffi_u32(id).is_none() {
                return std::ptr::null_mut();
            }
            // SAFETY: non-null input is bounded-scanned until this call returns.
            let Some(input_bytes) = (unsafe { bounded_json_bytes(input) }) else {
                return std::ptr::null_mut();
            };
            let value = WORKER_TABLE.with(|slot| {
                let (source, entries): (String, Vec<(String, String)>) =
                    serde_json::from_slice(input_bytes).ok()?;
                let table = slot.borrow().upgrade()?;
                let context = table.context(id).ok()?;
                let result = match context.register_mixin(source, entries) {
                    Ok(registration) => {
                        let committed = {
                            let mut contexts = table.contexts.lock();
                            if let Some(ctx_entry) = contexts.by_id.get_mut(&id)
                                && let Some(token) =
                                    cordis_core::__internal::fetch_checked_add_one_i32(
                                        &NEXT_MIXIN,
                                        Ordering::Relaxed,
                                    )
                            {
                                ctx_entry.mixins.insert(token);
                                table.mixins.lock().insert(token, (id, registration));
                                Ok(token)
                            } else {
                                Err(registration)
                            }
                        };
                        match committed {
                            Ok(token) => serde_json::json!({ "token": token, "conflict": null }),
                            Err(registration) => {
                                if !registration.dispose() {
                                    eprintln!(
                                        "Bun mixin rollback could not dispose retired projection {id}"
                                    );
                                }
                                return None;
                            }
                        }
                    }
                    Err(ForeignMixinError::TargetOccupied { target }) => {
                        serde_json::json!({ "token": null, "conflict": target })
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
            if positive_ffi_u32(id).is_none() || positive_ffi_u32(token).is_none() {
                return 0;
            }
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let registration = {
                    let mut contexts = table.contexts.lock();
                    let mut mixins = table.mixins.lock();
                    if !mixins.get(&token).is_some_and(|(owner, _)| *owner == id) {
                        return 0;
                    }
                    if let Some(ctx_entry) = contexts.by_id.get_mut(&id) {
                        ctx_entry.mixins.remove(&token);
                    }
                    mixins.remove(&token)
                };
                i32::from(registration.is_some_and(|(_, registration)| registration.dispose()))
            })
        })
    }

    /// Unsigned Service lookup entrypoint returning `((tag as u64) << 32) | (token as u64)`.
    ///
    /// # Safety
    ///
    /// `name` must point to a readable, NUL-terminated UTF-8 string for this call.
    pub unsafe extern "C" fn lookup_service(id: i32, name: *const c_char, strict: u8) -> u64 {
        ffi_guard(pack_service_lookup(BunServiceLookupTag::Error, 0), || {
            if positive_ffi_u32(id).is_none() {
                return pack_service_lookup(BunServiceLookupTag::Error, 0);
            }
            // SAFETY: non-null input is bounded-scanned until this call returns.
            let Some(name) = (unsafe { bounded_utf8(name, MAX_FFI_NAME_BYTES) }) else {
                return pack_service_lookup(BunServiceLookupTag::Error, 0);
            };
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return pack_service_lookup(BunServiceLookupTag::Error, 0);
                };
                let Ok(context) = table.context(id) else {
                    return pack_service_lookup(BunServiceLookupTag::Error, 0);
                };
                let contract = service_contract();
                let value = match context
                    .try_executor_local(&ServiceName::new(name), &contract)
                    .and_then(|reference| reference.value())
                {
                    Ok(value) => value,
                    Err(ExecutorLocalLookupError::Unavailable { .. }) => {
                        return pack_service_lookup(BunServiceLookupTag::Unavailable, 0);
                    }
                    Err(_) => return pack_service_lookup(BunServiceLookupTag::Error, 0),
                };
                let Some((provider, token)) = table.services.lock().get(&value).copied() else {
                    return pack_service_lookup(BunServiceLookupTag::Error, 0);
                };
                if strict != 0
                    && !table
                        .context(provider)
                        .and_then(|ctx| Ok(ctx.fiber_projection()?))
                        .is_ok_and(|fiber| fiber.state() == FiberState::Active)
                {
                    return pack_service_lookup(BunServiceLookupTag::Unavailable, 0);
                }
                pack_service_lookup(BunServiceLookupTag::Found, token.get())
            })
        })
    }

    /// Unsigned Service publication entrypoint returning [`BunServicePublishStatus`].
    ///
    /// # Safety
    ///
    /// `name` must point to a readable, NUL-terminated UTF-8 string for this call.
    pub unsafe extern "C" fn provide_service(id: i32, name: *const c_char, token: u32) -> u8 {
        ffi_guard(BunServicePublishStatus::Error as u8, || {
            let (Some(_), Some(token)) = (positive_ffi_u32(id), NonZeroU32::new(token)) else {
                return BunServicePublishStatus::StaleOrInvalid as u8;
            };
            // SAFETY: non-null input is bounded-scanned until this call returns.
            let Some(name) = (unsafe { bounded_utf8(name, MAX_FFI_NAME_BYTES) }) else {
                return BunServicePublishStatus::StaleOrInvalid as u8;
            };
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return BunServicePublishStatus::Error as u8;
                };
                let Ok(context) = table.context(id) else {
                    return BunServicePublishStatus::StaleOrInvalid as u8;
                };
                let contract = service_contract();
                let Ok(value) = context.bind_executor_local_value(contract.clone()) else {
                    return BunServicePublishStatus::StaleOrInvalid as u8;
                };
                let publication = match context.provide_executor_local(
                    ServiceName::new(name),
                    contract,
                    value.clone(),
                ) {
                    Ok(publication) => publication,
                    Err(ExecutorLocalPublishError::DuplicatePublication { .. }) => {
                        return BunServicePublishStatus::DuplicatePublication as u8;
                    }
                    Err(ExecutorLocalPublishError::ContractMismatch { .. }) => {
                        return BunServicePublishStatus::ContractMismatch as u8;
                    }
                    Err(ExecutorLocalPublishError::StaleGeneration) => {
                        return BunServicePublishStatus::StaleOrInvalid as u8;
                    }
                    Err(_) => return BunServicePublishStatus::Error as u8,
                };
                let committed = {
                    let mut contexts = table.contexts.lock();
                    if let Some(ctx_entry) = contexts.by_id.get_mut(&id) {
                        table.services.lock().insert(value.clone(), (id, token));
                        ctx_entry.services.insert(value);
                        true
                    } else {
                        false
                    }
                };
                if !committed {
                    if let Err(err) = publication.remove() {
                        eprintln!(
                            "Bun provide_service rollback failed on retired projection {id}: {err}"
                        );
                    }
                    return BunServicePublishStatus::StaleOrInvalid as u8;
                }
                BunServicePublishStatus::Ok as u8
            })
        })
    }

    /// Unsigned in-place Service replacement entrypoint returning [`BunServiceSetStatus`].
    ///
    /// # Safety
    ///
    /// `name` must point to a readable, NUL-terminated UTF-8 string for this call.
    pub unsafe extern "C" fn set_service(id: i32, name: *const c_char, token: u32) -> u8 {
        ffi_guard(BunServiceSetStatus::Error as u8, || {
            let (Some(_), Some(token)) = (positive_ffi_u32(id), NonZeroU32::new(token)) else {
                return BunServiceSetStatus::StaleOrInvalid as u8;
            };
            // SAFETY: non-null input is bounded-scanned until this call returns.
            let Some(name) = (unsafe { bounded_utf8(name, MAX_FFI_NAME_BYTES) }) else {
                return BunServiceSetStatus::StaleOrInvalid as u8;
            };
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return BunServiceSetStatus::Error as u8;
                };
                let Ok(context) = table.context(id) else {
                    return BunServiceSetStatus::StaleOrInvalid as u8;
                };
                let svc_name = ServiceName::new(name);
                let contract = service_contract();
                let Ok(value) = context.bind_executor_local_value(contract.clone()) else {
                    return BunServiceSetStatus::StaleOrInvalid as u8;
                };
                let previous = match context.set_executor_local(
                    svc_name.clone(),
                    contract.clone(),
                    value.clone(),
                ) {
                    Ok(previous) => previous,
                    Err(ExecutorLocalSetError::Unavailable { .. }) => {
                        return BunServiceSetStatus::Unavailable as u8;
                    }
                    Err(ExecutorLocalSetError::ForeignProvider { .. }) => {
                        return BunServiceSetStatus::ForeignProvider as u8;
                    }
                    Err(ExecutorLocalSetError::ContractMismatch { .. }) => {
                        return BunServiceSetStatus::ContractMismatch as u8;
                    }
                    Err(ExecutorLocalSetError::StaleGeneration) => {
                        return BunServiceSetStatus::StaleOrInvalid as u8;
                    }
                    Err(_) => return BunServiceSetStatus::Error as u8,
                };
                let committed = {
                    let mut contexts = table.contexts.lock();
                    if contexts.by_id.contains_key(&id) {
                        let mut services = table.services.lock();
                        if let Some((prev_owner, _)) = services.remove(&previous)
                            && let Some(owner_ctx) = contexts.by_id.get_mut(&prev_owner)
                        {
                            owner_ctx.services.remove(&previous);
                        }
                        services.insert(value.clone(), (id, token));
                        if let Some(ctx_entry) = contexts.by_id.get_mut(&id) {
                            ctx_entry.services.insert(value);
                        }
                        true
                    } else {
                        false
                    }
                };
                if !committed {
                    if let Err(err) = context.set_executor_local(svc_name, contract, previous) {
                        eprintln!(
                            "Bun set_service rollback failed on retired projection {id}: {err}"
                        );
                    }
                    return BunServiceSetStatus::StaleOrInvalid as u8;
                }
                BunServiceSetStatus::Ok as u8
            })
        })
    }

    /// Claim guest effects while the foreground graph's Contexts remain live.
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
                std::iter::from_fn(|| ordered.pop()).find_map(|(_, token)| {
                    effects
                        .remove(token)
                        .map(|registration| (token, registration))
                })
            };
            let Some((token, registration)) = item else {
                return failures;
            };
            struct DrainTokenGuard<'a> {
                table: &'a WorkerProjections,
                token: i32,
                armed: bool,
            }
            impl Drop for DrainTokenGuard<'_> {
                fn drop(&mut self) {
                    if self.armed {
                        let mut dispatch = self.table.effect_dispatch.lock();
                        dispatch.cancelled.insert(self.token);
                        dispatch.pending.remove(&self.token);
                    }
                }
            }
            let mut drain_guard = DrainTokenGuard {
                table: self,
                token,
                armed: true,
            };
            let dispose_res = registration.dispose().await;
            drain_guard.armed = false;
            self.effect_dispatch.lock().cancelled.remove(&token);
            if let Err(error) = dispose_res {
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
    ///
    /// Only accumulates `dispatch.failures` when the awaiting drain future is
    /// still live (`!reply.is_closed()`), preventing cancelled/timed-out drains
    /// from double-counting late callback completions.
    pub extern "C" fn settle_effect(token: i32, success: i32) {
        ffi_guard((), || {
            if positive_ffi_u32(token).is_none() {
                return;
            }
            WORKER_TABLE.with(|slot| {
                if let Some(table) = slot.borrow().upgrade() {
                    let mut dispatch = table.effect_dispatch.lock();
                    if let Some(reply) = dispatch.pending.remove(&token)
                        && !reply.is_closed()
                    {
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
            if positive_ffi_u32(id).is_none() {
                return 0;
            }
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
                let token_slot = Arc::new(AtomicI32::new(0));
                let closure_slot = Arc::clone(&token_slot);
                let weak = Arc::downgrade(&table);
                let registration = context.effect(move || async move {
                    let token = closure_slot.load(Ordering::Acquire);
                    if token <= 0 {
                        return Ok(());
                    }
                    let table = weak
                        .upgrade()
                        .ok_or_else(|| std::io::Error::other("Bun cleanup domain stopped"))?;
                    let (reply, result) = oneshot::channel();
                    let wake = {
                        let mut dispatch = table.effect_dispatch.lock();
                        if dispatch.cancelled.remove(&token) {
                            return Ok(());
                        }
                        let wake = dispatch.wake.ok_or_else(|| {
                            std::io::Error::other("Bun cleanup dispatcher stopped")
                        })?;
                        dispatch.pending.insert(token, reply);
                        wake
                    };
                    let mut pending_guard = PendingEffectGuard {
                        table: &table,
                        token,
                        completed: false,
                    };
                    wake(token);
                    let outcome = result.await;
                    pending_guard.completed = true;
                    if outcome == Ok(true) || table.effect_dispatch.lock().cancelled.remove(&token)
                    {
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
                    if let Some(owner) = contexts.by_id.get(&id)
                        && let Some(token) = cordis_core::__internal::fetch_checked_add_one_i32(
                            &NEXT_EFFECT,
                            Ordering::Relaxed,
                        )
                    {
                        token_slot.store(token, Ordering::Release);
                        table
                            .effects
                            .lock()
                            .insert(token, id, owner.uid, registration);
                        return token;
                    }
                }
                if !registration.disarm() {
                    eprintln!("Bun open_effect rollback could not disarm retired projection {id}");
                }
                0
            })
        })
    }

    /// Claim the cleanup manually, or release its completed Worker token.
    pub extern "C" fn close_effect(token: i32, disarm: i32) -> i32 {
        ffi_guard(0, || {
            if positive_ffi_u32(token).is_none() {
                return 0;
            }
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

    /// Register one generation-owned listener in the Core EventStore using
    /// `cordis_plugin_abi::c_abi_v1::LISTENER_FLAG_*`.
    ///
    /// # Safety
    ///
    /// `name` must point to a readable, NUL-terminated UTF-8 string.
    pub unsafe extern "C" fn register_listener(id: i32, name: *const c_char, flags: i32) -> i32 {
        ffi_guard(0, || {
            if positive_ffi_u32(id).is_none() || flags < 0 || (flags & !KNOWN_LISTENER_FLAGS) != 0 {
                return 0;
            }
            // SAFETY: non-null input is bounded-scanned until this call returns.
            let Some(name) = (unsafe { bounded_utf8(name, MAX_FFI_NAME_BYTES) }) else {
                return 0;
            };
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let Ok(context) = table.context(id) else {
                    return 0;
                };
                let options = cordis_foreign::dual_lane::listener_options_from_flags(flags as u8);
                let token_slot = Arc::new(AtomicI32::new(0));
                let closure_slot = Arc::clone(&token_slot);
                let registration = context.on_dynamic_named::<BunNamedEvent, _, _, _, _, _, _>(
                    name.to_owned(),
                    move |_, invoke| {
                        let closure_slot = Arc::clone(&closure_slot);
                        async move {
                            let token = closure_slot.load(Ordering::Acquire);
                            if token > 0 && invoke(token) == 0 {
                                Ok(None)
                            } else {
                                Err(std::io::Error::other("Bun listener failed"))
                            }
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
                let committed = {
                    let mut contexts = table.contexts.lock();
                    if let Some(ctx_entry) = contexts.by_id.get_mut(&id)
                        && let Some(token) = cordis_core::__internal::fetch_checked_add_one_i32(
                            &NEXT_LISTENER,
                            Ordering::Relaxed,
                        )
                    {
                        token_slot.store(token, Ordering::Release);
                        ctx_entry.listeners.insert(token);
                        let mut listeners = table.listeners.lock();
                        listeners
                            .by_registration
                            .insert(registration.correlation_id(), token);
                        listeners.by_token.insert(token, (id, registration));
                        Ok(token)
                    } else {
                        Err(registration)
                    }
                };
                match committed {
                    Ok(token) => token,
                    Err(registration) => {
                        if !registration.remove() {
                            eprintln!(
                                "Bun register_listener rollback failed on retired projection {id}"
                            );
                        }
                        0
                    }
                }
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
            if positive_ffi_u32(id).is_none() {
                return std::ptr::null_mut();
            }
            // SAFETY: non-null input is bounded-scanned until this call returns.
            let Some(name) = (unsafe { bounded_utf8(name, MAX_FFI_NAME_BYTES) }) else {
                return std::ptr::null_mut();
            };
            WORKER_TABLE.with(|slot| {
                let candidate = (|| {
                    let table = slot.borrow().upgrade()?;
                    let context = table.context(id).ok()?;
                    let (epoch, length, listener) = context
                        .named_emit_candidate::<BunNamedEvent>(
                            name.to_owned(),
                            NonZeroU32::new(epoch),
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
            if positive_ffi_u32(id).is_none() || positive_ffi_u32(token).is_none() {
                return 0;
            }
            // SAFETY: non-null input is bounded-scanned until this call returns.
            let Some(name) = (unsafe { bounded_utf8(name, MAX_FFI_NAME_BYTES) }) else {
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
            if positive_ffi_u32(id).is_none() {
                return -1;
            }
            let Some(invoke) = invoke else {
                return -1;
            };
            // SAFETY: non-null inputs are bounded-scanned until this call returns.
            let (Some(name), Some(selection_bytes)) = (unsafe {
                (
                    bounded_utf8(name, MAX_FFI_NAME_BYTES),
                    bounded_json_bytes(selection),
                )
            }) else {
                return -1;
            };
            let Ok(selection) = serde_json::from_slice::<Option<Vec<i32>>>(selection_bytes) else {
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
            if positive_ffi_u32(token).is_none() {
                return 0;
            }
            WORKER_TABLE.with(|slot| {
                let Some(table) = slot.borrow().upgrade() else {
                    return 0;
                };
                let registration = {
                    let mut contexts = table.contexts.lock();
                    let mut listeners = table.listeners.lock();
                    let registration = listeners.by_token.remove(&token);
                    if let Some((owner, ref entry)) = registration {
                        listeners.by_registration.remove(&entry.correlation_id());
                        if let Some(ctx_entry) = contexts.by_id.get_mut(&owner) {
                            ctx_entry.listeners.remove(&token);
                        }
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
            "generationProjections": self.contexts.lock().by_id.len(),
            "serviceProjections": self.services.lock().len(),
            "effectRegistrations": self.effects.lock().by_token.len(),
            "effectDispatchCallbacks": effect_callbacks,
            "effectDispatchReplies": effect_replies,
            "effectCallbackFailures": effect_failures,
            "childHandles": self.children.lock().by_id.len(),
            "childReactivationCallbacks": usize::from(self.child_reactivation.lock().is_some()),
            "mixinRegistrations": self.mixins.lock().len(),
            "eventRegistrations": event_registrations,
        })
    }

    /// Count registered projections, including any generation in cleanup.
    pub fn live_count(&self) -> usize {
        self.contexts.lock().by_id.len()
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
        // Lock hierarchy: hold `contexts` while updating `fiber_ids` refcounts
        // and draining per-projection `O(k)` handle sets.
        let retired = {
            let mut contexts = self.owner.contexts.lock();
            let retired = contexts.by_id.remove(&self.id);
            if let Some(ref retired) = retired {
                let mut has_root_context = false;
                if let Some((_, bucket)) = contexts.by_root.get_mut(&retired.root) {
                    bucket.remove(&self.id);
                    if bucket.is_empty() {
                        contexts.by_root.remove(&retired.root);
                    } else {
                        has_root_context = true;
                    }
                }
                let has_root_children = self
                    .owner
                    .children
                    .lock()
                    .by_root
                    .contains_key(&retired.root);
                if !has_root_context && !has_root_children {
                    self.owner.registry.lock().remove_root(retired.root);
                    self.owner.realms.lock().remove_root(retired.root);
                }
                let root_still_pinned = has_root_context
                    || has_root_children
                    || self.owner.registry.lock().contains_root(retired.root)
                    || self.owner.realms.lock().contains_root(retired.root);
                self.owner.fiber_ids.lock().release_pair(
                    &retired.root_fiber_id,
                    &retired.fiber_id,
                    root_still_pinned,
                );
            }
            retired
        };
        if let Some(mut retired) = retired {
            if !retired.mixins.is_empty() {
                let mut mixins = self.owner.mixins.lock();
                for token in retired.mixins.drain() {
                    mixins.remove(&token);
                }
            }
            if !retired.listeners.is_empty() {
                let mut listeners = self.owner.listeners.lock();
                for token in retired.listeners.drain() {
                    if let Some((_, entry)) = listeners.by_token.remove(&token) {
                        listeners.by_registration.remove(&entry.correlation_id());
                    }
                }
            }
            self.owner
                .effects
                .lock()
                .retire_projection(self.id, retired.uid);
            if !retired.services.is_empty() {
                let mut services = self.owner.services.lock();
                for val in retired.services.drain() {
                    services.remove(&val);
                }
            }
        }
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
    #[cfg(not(miri))]
    use crate::test_harness::{self as harness, cordis_test};

    #[cfg(not(miri))]
    #[derive(Clone)]
    struct CaptureExec(Arc<Mutex<Vec<ForeignContext>>>);

    #[cfg(not(miri))]
    struct CaptureInst(Arc<Mutex<Vec<ForeignContext>>>);

    #[cfg(not(miri))]
    impl cordis_foreign::ForeignInstance for CaptureInst {
        type Error = std::io::Error;

        fn activate<'a>(
            &'a mut self,
            context: ForeignContext,
        ) -> cordis_foreign::ExecutorFuture<'a, Result<(), Self::Error>> {
            self.0.lock().push(context);
            Box::pin(async { Ok(()) })
        }

        fn close(self) -> cordis_foreign::ExecutorFuture<'static, Result<(), Self::Error>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[cfg(not(miri))]
    impl cordis_foreign::PluginExecutor for CaptureExec {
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
        ) -> cordis_foreign::ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
            let slot = Arc::clone(&self.0);
            Box::pin(async move { Ok(CaptureInst(slot)) })
        }
    }

    #[cfg(not(miri))]
    async fn spawn_captured_contexts(
        root: &cordis_core::Context,
        count: usize,
    ) -> (Vec<cordis_core::FiberHandle>, Vec<ForeignContext>) {
        let captured = Arc::new(Mutex::new(Vec::with_capacity(count)));
        let exec = Arc::new(CaptureExec(Arc::clone(&captured)));
        let mut handles = Vec::with_capacity(count);
        for idx in 0..count {
            let plugin =
                cordis_foreign::ForeignPlugin::new(format!("bun/proj-{idx}"), Arc::clone(&exec));
            let def = cordis_core::Plugin::prepare(&plugin, ()).unwrap();
            handles.push(
                root.spawn(cordis_core::PreparedPlugin::from_input(plugin, def))
                    .await
                    .unwrap(),
            );
        }
        let contexts = captured.lock().drain(..).collect();
        (handles, contexts)
    }

    #[cfg(not(miri))]
    cordis_test! {
        async fn fiber_drain_keeps_new_work_in_reverse_order_and_unsigned_service_ops_hold() {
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

            extern "C" fn noop_effect_wake(_: i32) {}
            extern "C" fn noop_reactivate(_op: u8, _id: u32) {}

            let (handles, mut fcs) = spawn_captured_contexts(&root, 2).await;
            let fc2 = fcs.pop().unwrap();
            let fc1 = fcs.pop().unwrap();
            let rt_handle = tokio::runtime::Handle::current();

            std::thread::spawn(move || {
                let _rt_enter = rt_handle.enter();
                let worker = Arc::new(WorkerProjections::default());
                worker.bind_current_worker().expect("bind worker thread");

                let p1 = worker.project(fc1).expect("first projection");
                let p2 = worker.project(fc2).expect("second projection");
                assert!(p1.id() >= 1);
                assert_eq!(p2.id(), p1.id() + 1);

                // Unsigned Service lookup / provide / set bijection & high-bit token (> i32::MAX).
                let high_token = 0x8000_0042_u32;
                let miss = unsafe {
                    WorkerProjections::lookup_service(p1.id(), c"bun.svc.alpha".as_ptr(), 0)
                };
                assert_eq!(miss >> 32, BunServiceLookupTag::Unavailable as u64);
                assert_eq!(miss as u32, 0);

                assert_eq!(
                    unsafe {
                        WorkerProjections::provide_service(
                            p1.id(),
                            c"bun.svc.alpha".as_ptr(),
                            high_token,
                        )
                    },
                    BunServicePublishStatus::Ok as u8
                );
                assert_eq!(
                    unsafe {
                        WorkerProjections::provide_service(
                            p1.id(),
                            c"bun.svc.alpha".as_ptr(),
                            high_token + 1,
                        )
                    },
                    BunServicePublishStatus::DuplicatePublication as u8
                );
                let found = unsafe {
                    WorkerProjections::lookup_service(p2.id(), c"bun.svc.alpha".as_ptr(), 1)
                };
                assert_eq!(found >> 32, BunServiceLookupTag::Found as u64);
                assert_eq!(found as u32, high_token);

                let root_uid = worker.contexts.lock().by_id[&p1.id()].root;
                assert_eq!(
                    unsafe {
                        WorkerProjections::root_service(root_uid, c"bun.svc.alpha".as_ptr())
                    },
                    high_token
                );

                // Foreign fiber cannot `set_service` p1's publication.
                assert_eq!(
                    unsafe {
                        WorkerProjections::set_service(
                            p2.id(),
                            c"bun.svc.alpha".as_ptr(),
                            high_token + 2,
                        )
                    },
                    BunServiceSetStatus::ForeignProvider as u8
                );
                assert_eq!(
                    unsafe {
                        WorkerProjections::set_service(
                            p1.id(),
                            c"bun.svc.alpha".as_ptr(),
                            high_token + 3,
                        )
                    },
                    BunServiceSetStatus::Ok as u8
                );

                let reg1 = WorkerProjections::new_registry_identity(root_uid);
                let reg2 = WorkerProjections::new_registry_identity(root_uid);
                assert!(reg1 >= 1);
                assert_eq!(reg2, reg1 + 1);
                assert_eq!(WorkerProjections::registry_identity_live(reg1), 0);

                worker.effect_dispatch.lock().wake = Some(noop_effect_wake);
                let eff1 = WorkerProjections::open_effect(p1.id());
                let eff2 = WorkerProjections::open_effect(p1.id());
                assert!(eff1 >= 1);
                assert_eq!(eff2, eff1 + 1);
                assert_eq!(WorkerProjections::close_effect(eff1, 1), 1);
                assert_eq!(WorkerProjections::close_effect(eff1, 1), 0);
                assert_eq!(WorkerProjections::close_effect(eff2, 0), 1);

                let lis1 = unsafe {
                    WorkerProjections::register_listener(
                        p1.id(),
                        c"bun.cas.ev".as_ptr(),
                        KNOWN_LISTENER_FLAGS,
                    )
                };
                assert!(lis1 >= 1);

                assert_eq!(
                    WorkerProjections::replace_registry_identity(root_uid, reg1, reg2),
                    1
                );
                assert_eq!(
                    WorkerProjections::resolve_registry_identity(root_uid, reg1),
                    reg2
                );
                let reg3 = WorkerProjections::new_registry_identity(root_uid);
                assert_eq!(
                    unsafe {
                        WorkerProjections::replace_children(
                            root_uid,
                            reg2,
                            reg3,
                            cr#"[[],[]]"#.as_ptr(),
                        )
                    },
                    1
                );

                let live_c1 = unsafe {
                    WorkerProjections::start_child(
                        p1.id(),
                        reg3,
                        cr#"["live-child-a",["missing-dep"],{"svc-a":"r1"}]"#.as_ptr(),
                    )
                };
                assert!(live_c1 >= 1);
                for _ in 0..40 {
                    if WorkerProjections::registry_identity_live(reg3) == 1 {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                assert_eq!(WorkerProjections::registry_identity_live(reg3), 1);
                assert_eq!(WorkerProjections::registry_size(root_uid), 1);
                assert_eq!(WorkerProjections::release_registry_identity(reg3), 0);

                let mixin_raw = unsafe {
                    WorkerProjections::register_mixin(
                        p1.id(),
                        cr#"["bun.mixin.src",[["bun.mixin.dst","bun.mixin.src"]]]"#.as_ptr(),
                    )
                };
                assert!(!mixin_raw.is_null());
                let mixin_json = unsafe { CString::from_raw(mixin_raw) }
                    .into_string()
                    .unwrap();
                let parsed: serde_json::Value = serde_json::from_str(&mixin_json).unwrap();
                assert!(parsed["token"].as_i64().unwrap_or(0) >= 1);

                assert_eq!(WorkerProjections::configure_child_reactivation(None), 0);
                assert_eq!(
                    WorkerProjections::configure_child_reactivation(Some(noop_reactivate)),
                    1
                );
                assert_eq!(
                    WorkerProjections::configure_child_reactivation(Some(noop_reactivate)),
                    0
                );

                WorkerProjections::stop_effect_dispatch();
                worker.interrupt();
                drop(p1);
                drop(p2);
                let ledger = worker.terminal_ledger();
                assert!(
                    ledger
                        .as_object()
                        .unwrap()
                        .values()
                        .all(|v| v.as_u64() == Some(0)),
                    "non-zero terminal ledger: {ledger}"
                );
            })
            .join()
            .expect("worker projection thread");

            for h in handles {
                h.dispose().await.unwrap();
            }
        }
    }

    // =========================================================================
    // Section 1: Rejected-Path Zero-Handle-Burn Table
    // =========================================================================
    #[cfg(not(miri))]
    cordis_test! {
        async fn rejected_operations_burn_zero_monotonic_handles() {
            extern "C" fn noop_wake(_: i32) {}

            let root = cordis_core::Context::new();
            let (mut handles, mut fcs) = spawn_captured_contexts(&root, 2).await;
            let live_fc = fcs.remove(0);
            let stale_fc = fcs.remove(0);
            let stale_handle = handles.remove(1);
            stale_handle.dispose().await.unwrap();

            let rt_handle = tokio::runtime::Handle::current();
            std::thread::spawn(move || {
                let _rt_enter = rt_handle.enter();
                let worker = Arc::new(WorkerProjections::default());
                worker.bind_current_worker().unwrap();
                worker.effect_dispatch.lock().wake = Some(noop_wake);

                let live_p = worker.project(live_fc).unwrap();
                let root_uid = worker.contexts.lock().by_id[&live_p.id()].root;
                let reg = WorkerProjections::new_registry_identity(root_uid);
                assert!(reg > 0);

                // Seed one occupied mixin target so `TargetOccupied` conflict is tested too.
                let seed_raw = unsafe {
                    WorkerProjections::register_mixin(
                        live_p.id(),
                        cr#"["src.a",[["occupied.prop","k"]]]"#.as_ptr(),
                    )
                };
                assert!(!seed_raw.is_null());
                unsafe { WorkerProjections::release_fiber_metadata(seed_raw) };

                let proj_before = NEXT_PROJECTION.load(Ordering::SeqCst);
                let mixin_before = NEXT_MIXIN.load(Ordering::SeqCst);
                let effect_before = NEXT_EFFECT.load(Ordering::SeqCst);
                let listener_before = NEXT_LISTENER.load(Ordering::SeqCst);

                // 1. Stale `project`
                assert!(worker.project(stale_fc).is_err());
                // 2. Rejected `start_child` (stale parent, bad JSON, >64-depth JSON, bad registry)
                let deep_json = format!("{}0{}", "[".repeat(65), "]".repeat(65));
                let deep_c = CString::new(deep_json).unwrap();
                assert_eq!(
                    unsafe {
                        WorkerProjections::start_child(
                            999_999,
                            reg,
                            cr#"["c",[],{}]"#.as_ptr(),
                        )
                    },
                    0
                );
                assert_eq!(
                    unsafe {
                        WorkerProjections::start_child(live_p.id(), reg, deep_c.as_ptr())
                    },
                    0
                );
                assert_eq!(
                    unsafe {
                        WorkerProjections::start_child(
                            live_p.id(),
                            999_999,
                            cr#"["c",[],{}]"#.as_ptr(),
                        )
                    },
                    0
                );
                // 3. Rejected `register_mixin` (stale generation + TargetOccupied conflict)
                assert!(
                    unsafe {
                        WorkerProjections::register_mixin(
                            999_999,
                            cr#"["s",[["p","k"]]]"#.as_ptr(),
                        )
                    }
                    .is_null()
                );
                let conflict_raw = unsafe {
                    WorkerProjections::register_mixin(
                        live_p.id(),
                        cr#"["src.b",[["occupied.prop","k2"]]]"#.as_ptr(),
                    )
                };
                assert!(!conflict_raw.is_null());
                let conflict_val: serde_json::Value = serde_json::from_str(
                    unsafe { CString::from_raw(conflict_raw) }
                        .to_str()
                        .unwrap(),
                )
                .unwrap();
                assert!(conflict_val["token"].is_null(), "expected null token: {conflict_val}");
                assert_eq!(conflict_val["conflict"], "occupied.prop");

                // 4. Rejected `open_effect` (invalid/stale IDs)
                assert_eq!(WorkerProjections::open_effect(0), 0);
                assert_eq!(WorkerProjections::open_effect(-5), 0);
                assert_eq!(WorkerProjections::open_effect(999_999), 0);

                // 5. Rejected `register_listener` (stale ID, unknown high flag bit, negative flag, null ptr)
                assert_eq!(
                    unsafe {
                        WorkerProjections::register_listener(999_999, c"ev".as_ptr(), 0)
                    },
                    0
                );
                assert_eq!(
                    unsafe {
                        WorkerProjections::register_listener(live_p.id(), c"ev".as_ptr(), 1 << 5)
                    },
                    0
                );
                assert_eq!(
                    unsafe {
                        WorkerProjections::register_listener(live_p.id(), c"ev".as_ptr(), -1)
                    },
                    0
                );
                assert_eq!(
                    unsafe {
                        WorkerProjections::register_listener(
                            live_p.id(),
                            std::ptr::null(),
                            0,
                        )
                    },
                    0
                );

                // 6. Interrupt fence rejects `start_child` without burning `NEXT_PROJECTION`.
                worker.interrupt();
                assert_eq!(
                    unsafe {
                        WorkerProjections::start_child(
                            live_p.id(),
                            reg,
                            cr#"["fenced",[],{}]"#.as_ptr(),
                        )
                    },
                    0
                );

                assert_eq!(NEXT_PROJECTION.load(Ordering::SeqCst), proj_before);
                assert_eq!(NEXT_MIXIN.load(Ordering::SeqCst), mixin_before);
                assert_eq!(NEXT_EFFECT.load(Ordering::SeqCst), effect_before);
                assert_eq!(NEXT_LISTENER.load(Ordering::SeqCst), listener_before);
                drop(live_p);
            })
            .join()
            .unwrap();

            for h in handles {
                h.dispose().await.unwrap();
            }
        }
    }

    // =========================================================================
    // Section 2: PendingEffectGuard Cancellation & Closed-Waiter Settlement
    // =========================================================================
    #[cfg(not(miri))]
    cordis_test! {
        async fn pending_effect_guard_cleans_up_cancelled_drain_without_false_failure() {
            static LAST_EFFECT_TOKEN: AtomicI32 = AtomicI32::new(0);
            static WAKE_SIGNAL: std::sync::LazyLock<tokio::sync::Notify> =
                std::sync::LazyLock::new(tokio::sync::Notify::new);
            extern "C" fn capture_wake(token: i32) {
                LAST_EFFECT_TOKEN.store(token, Ordering::Release);
                WAKE_SIGNAL.notify_one();
            }

            let root = cordis_core::Context::new();
            let (handles, mut fcs) = spawn_captured_contexts(&root, 1).await;
            let fc = fcs.pop().unwrap();
            let rt_handle = tokio::runtime::Handle::current();

            let (worker, proj) = std::thread::spawn(move || {
                let _rt_enter = rt_handle.enter();
                let worker = Arc::new(WorkerProjections::default());
                worker.bind_current_worker().unwrap();
                assert_eq!(
                    WorkerProjections::configure_effect_wake(Some(capture_wake)),
                    1
                );
                let proj = worker.project(fc).unwrap();
                let tok = WorkerProjections::open_effect(proj.id());
                assert!(tok > 0);
                (worker, proj)
            })
            .join()
            .unwrap();

            LAST_EFFECT_TOKEN.store(0, Ordering::Release);
            {
                let wake_wait = WAKE_SIGNAL.notified();
                tokio::pin!(wake_wait);
                wake_wait.as_mut().enable();
                let mut drain_fut = Box::pin(worker.drain_effects(&[]));
                let waker = std::task::Waker::noop();
                let mut cx = std::task::Context::from_waker(waker);
                assert!(drain_fut.as_mut().poll(&mut cx).is_pending());
                wake_wait.await;
                let dispatched = LAST_EFFECT_TOKEN.load(Ordering::Acquire);
                assert!(dispatched > 0);
                assert_eq!(worker.effect_dispatch.lock().pending.len(), 1);
                // Dropping `drain_fut` cancels the effect future mid-flight.
                drop(drain_fut);
            }
            assert_eq!(
                worker.effect_dispatch.lock().pending.len(),
                0,
                "PendingEffectGuard must remove cancelled token from pending map"
            );

            // Late `settle_effect(..., 0)` on the worker thread must be a no-op
            // and must not increment `effect_failures()`.
            let worker_ref = Arc::clone(&worker);
            let late_tok = LAST_EFFECT_TOKEN.load(Ordering::Acquire);
            std::thread::spawn(move || {
                WORKER_TABLE.with(|slot| *slot.borrow_mut() = Arc::downgrade(&worker_ref));
                WorkerProjections::settle_effect(late_tok, 0);
            })
            .join()
            .unwrap();
            assert_eq!(worker.effect_failures(), 0);

            drop(proj);
            for h in handles {
                h.dispose().await.unwrap();
            }
        }
    }

    // =========================================================================
    // Section 3: 512-Instance O(k) Bucketed Retirement & SplitMix64 Differential
    // =========================================================================
    #[cfg(not(miri))]
    cordis_test! {
        async fn bucketed_512_projection_retirement_matches_splitmix64_model() {
            let root = cordis_core::Context::new();
            let count = 512usize;
            let (handles, fcs) = spawn_captured_contexts(&root, count).await;
            let rt_handle = tokio::runtime::Handle::current();

            std::thread::spawn(move || {
                let _rt_enter = rt_handle.enter();
                let worker = Arc::new(WorkerProjections::default());
                worker.bind_current_worker().unwrap();

                let mut active: BTreeMap<usize, Projection> = BTreeMap::new();
                let mut model_services: BTreeSet<usize> = BTreeSet::new();
                let mut model_listeners: BTreeSet<usize> = BTreeSet::new();

                for (idx, fc) in fcs.into_iter().enumerate() {
                    let p = worker.project(fc).unwrap();
                    let svc_name = CString::new(format!("bun.bulk.svc.{idx}")).unwrap();
                    assert_eq!(
                        unsafe {
                            WorkerProjections::provide_service(
                                p.id(),
                                svc_name.as_ptr(),
                                (idx as u32) + 1,
                            )
                        },
                        BunServicePublishStatus::Ok as u8
                    );
                    let ev_name = CString::new(format!("bun.bulk.ev.{idx}")).unwrap();
                    let l_tok = unsafe {
                        WorkerProjections::register_listener(p.id(), ev_name.as_ptr(), 0)
                    };
                    assert!(l_tok > 0);
                    active.insert(idx, p);
                    model_services.insert(idx);
                    model_listeners.insert(idx);
                }

                // Deterministic SplitMix64 permutation retiring all 512 projections.
                let mut state = 0x9E37_79B9_7F4A_7C15_u64;
                let mut next_u64 = || {
                    state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
                    let mut z = state;
                    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                    z ^ (z >> 31)
                };

                let mut order: Vec<usize> = (0..count).collect();
                for i in (1..count).rev() {
                    let j = (next_u64() as usize) % (i + 1);
                    order.swap(i, j);
                }

                for idx in order {
                    let dropped = active.remove(&idx).unwrap();
                    drop(dropped);
                    model_services.remove(&idx);
                    model_listeners.remove(&idx);

                    assert_eq!(worker.live_count(), active.len());
                    assert_eq!(worker.services.lock().len(), model_services.len());
                    assert_eq!(worker.listeners.lock().by_token.len(), model_listeners.len());
                }

                let ledger = worker.terminal_ledger();
                assert!(
                    ledger
                        .as_object()
                        .unwrap()
                        .values()
                        .all(|v| v.as_u64() == Some(0)),
                    "expected zero terminal ledger after 512 retirements: {ledger}"
                );
            })
            .join()
            .unwrap();

            for h in handles {
                h.dispose().await.unwrap();
            }
        }
    }
}
