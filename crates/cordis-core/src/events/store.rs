//! Runtime-local Event contract and listener storage.

use super::listener::{CallbackFuture, ErasedAroundListener, ErasedListener, ListenerOptions};
use super::types::{
    DispatchError, Event, EventName, EventOperation, ListenerRegistrationId, ListenerRole,
    OpaqueWirePayload, Routing,
};

pub(crate) type ErasedPrefixWireListener = Arc<
    dyn Fn(&Arc<crate::context::Root>, &str, OpaqueWirePayload) -> CallbackFuture + Send + Sync,
>;
use crate::context::{Context, ScopeNode};
use crate::gated::{PublishRefused, PublishStep};
use parking_lot::RwLock;
use std::any::TypeId;
use std::collections::{BTreeMap, HashMap};
#[cfg(feature = "experimental-foreign")]
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(test)]
use parking_lot::Mutex;

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OverlapProbePoint {
    BeforeRegistration,
    AfterRegistration,
    AfterRemoval,
    #[cfg(feature = "experimental-foreign")]
    BeforeFilteredEmit,
}

#[cfg(test)]
struct OverlapProbe {
    point: OverlapProbePoint,
    event: &'static str,
    entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

#[cfg(test)]
pub(super) struct OverlapProbeControl {
    entered: tokio::sync::oneshot::Receiver<()>,
    release: Option<std::sync::mpsc::SyncSender<()>>,
    store: Arc<EventStore>,
}

#[cfg(test)]
impl OverlapProbeControl {
    pub(super) async fn entered(&mut self) {
        (&mut self.entered)
            .await
            .expect("probe operation ended before reaching its boundary");
    }

    pub(super) fn release(&mut self) {
        self.release
            .take()
            .expect("probe releases once")
            .send(())
            .expect("probe operation ended before release");
    }
}

#[cfg(test)]
impl Drop for OverlapProbeControl {
    fn drop(&mut self) {
        *self.store.overlap_probe.lock() = None;
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
    }
}

#[cfg(test)]
pub(super) fn install_overlap_probe(
    store: &Arc<EventStore>,
    point: OverlapProbePoint,
    event: &'static str,
) -> OverlapProbeControl {
    let (entered, entered_rx) = tokio::sync::oneshot::channel();
    let (release, release_rx) = std::sync::mpsc::sync_channel(0);
    let mut slot = store.overlap_probe.lock();
    assert!(slot.is_none(), "probe already installed");
    *slot = Some(Arc::new(OverlapProbe {
        point,
        event,
        entered: Mutex::new(Some(entered)),
        release: Mutex::new(release_rx),
    }));
    OverlapProbeControl {
        entered: entered_rx,
        release: Some(release),
        store: store.clone(),
    }
}

#[cfg(test)]
pub(super) fn reach_overlap_probe(store: &EventStore, point: OverlapProbePoint, event: &EventName) {
    let probe = {
        let mut installed = store.overlap_probe.lock();
        installed
            .as_ref()
            .filter(|probe| probe.point == point && probe.event == event.as_str())
            .cloned()
            .inspect(|_| {
                installed.take();
            })
    };
    let Some(probe) = probe else {
        return;
    };
    if let Some(entered) = probe.entered.lock().take() {
        let _ = entered.send(());
    }
    probe
        .release
        .lock()
        .recv()
        .expect("probe controller dropped before release");
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct NativeEventContract {
    pub(crate) args: TypeId,
    pub(crate) output: TypeId,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum EventContract {
    Native(NativeEventContract),
    Wire,
    Dual(NativeEventContract),
    #[cfg(feature = "experimental-foreign")]
    Portable {
        args: crate::service::PortableContract,
        output: crate::service::PortableContract,
    },
}

impl EventContract {
    pub(crate) fn of<E: Event>() -> Self {
        Self::Native(NativeEventContract {
            args: TypeId::of::<E::Args>(),
            output: TypeId::of::<E::Output>(),
        })
    }

    pub(crate) fn dual<E: Event>() -> Self {
        Self::Dual(NativeEventContract {
            args: TypeId::of::<E::Args>(),
            output: TypeId::of::<E::Output>(),
        })
    }

    #[cfg(feature = "experimental-foreign")]
    pub(crate) fn portable(
        args: crate::service::PortableContract,
        output: crate::service::PortableContract,
    ) -> Self {
        Self::Portable { args, output }
    }
}

/// Coexisting per-`EventName` lane contract bindings.
///
/// Native `(Args, Output)` `TypeId` contracts validate against `native` and
/// always coexist with wire listeners/dispatches on the same `EventName`.
/// Legacy `Portable` packet contracts remain mutually exclusive with `native`.
#[derive(Clone, Default, PartialEq, Eq)]
struct EventContractBinding {
    native: Option<NativeEventContract>,
    #[cfg(feature = "experimental-foreign")]
    portable: Option<(
        crate::service::PortableContract,
        crate::service::PortableContract,
    )>,
}

impl EventContractBinding {
    fn conflicts(&self, contract: &EventContract) -> bool {
        match contract {
            EventContract::Native(native) | EventContract::Dual(native) => {
                #[cfg(feature = "experimental-foreign")]
                if self.portable.is_some() {
                    return true;
                }
                self.native.as_ref().is_some_and(|bound| bound != native)
            }
            EventContract::Wire => false,
            #[cfg(feature = "experimental-foreign")]
            EventContract::Portable { args, output } => {
                self.native.is_some()
                    || self
                        .portable
                        .as_ref()
                        .is_some_and(|(a, o)| a != args || o != output)
            }
        }
    }

    fn matches(&self, contract: &EventContract) -> bool {
        match contract {
            EventContract::Native(native) | EventContract::Dual(native) => {
                #[cfg(feature = "experimental-foreign")]
                if self.portable.is_some() {
                    return false;
                }
                self.native.as_ref() == Some(native)
            }
            EventContract::Wire => true,
            #[cfg(feature = "experimental-foreign")]
            EventContract::Portable { args, output } => {
                self.native.is_none()
                    && self
                        .portable
                        .as_ref()
                        .is_some_and(|(a, o)| a == args && o == output)
            }
        }
    }

    fn bind(&mut self, contract: &EventContract) -> Result<(), ()> {
        if self.conflicts(contract) {
            return Err(());
        }
        match contract {
            EventContract::Native(native) | EventContract::Dual(native) => {
                self.native = Some(native.clone());
            }
            EventContract::Wire => {}
            #[cfg(feature = "experimental-foreign")]
            EventContract::Portable { args, output } => {
                self.portable = Some((args.clone(), output.clone()));
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
#[doc(hidden)]
pub enum HookKind {
    Plain {
        role: ListenerRole,
        callback: ErasedListener,
    },
    WirePrefix {
        callback: ErasedPrefixWireListener,
    },
    Around(ErasedAroundListener),
    #[cfg(feature = "experimental-foreign")]
    Dynamic {
        plain: ErasedListener,
        around: ErasedAroundListener,
    },
}

impl HookKind {
    pub(crate) fn role(&self) -> ListenerRole {
        match self {
            Self::Plain { role, .. } => *role,
            Self::WirePrefix { .. } => ListenerRole::Responder,
            Self::Around(_) => ListenerRole::Around,
            #[cfg(feature = "experimental-foreign")]
            Self::Dynamic { .. } => ListenerRole::Dynamic,
        }
    }

    pub(crate) fn supports(&self, operation: EventOperation) -> bool {
        match self {
            Self::Plain { role, .. } => match operation {
                EventOperation::Emit | EventOperation::EmitParallel | EventOperation::Query => {
                    matches!(role, ListenerRole::Observer | ListenerRole::Responder)
                }
                EventOperation::Waterfall => matches!(role, ListenerRole::Mapper),
            },
            Self::WirePrefix { .. } => true,
            Self::Around(_) => matches!(operation, EventOperation::Waterfall),
            #[cfg(feature = "experimental-foreign")]
            Self::Dynamic { .. } => true,
        }
    }
}

/// 3-way execution lane stored inside a single [`HookEntry`].
#[derive(Clone)]
pub(crate) enum HookLane {
    NativeOnly(HookKind),
    WireOnly {
        hook: HookKind,
        codec_mask: crate::codec::WireCodecMask,
    },
    Dual {
        native: HookKind,
        wire: HookKind,
        codec_mask: crate::codec::WireCodecMask,
    },
}

impl HookLane {
    #[inline]
    pub(crate) fn role(&self) -> ListenerRole {
        match self {
            Self::NativeOnly(kind) => kind.role(),
            Self::WireOnly { hook, .. } => hook.role(),
            Self::Dual { native, .. } => native.role(),
        }
    }

    #[inline]
    pub(crate) fn supports(&self, operation: EventOperation) -> bool {
        match self {
            Self::NativeOnly(kind) => kind.supports(operation),
            Self::WireOnly { hook, .. } => hook.supports(operation),
            Self::Dual { native, wire, .. } => {
                native.supports(operation) && wire.supports(operation)
            }
        }
    }

    #[inline]
    pub(crate) fn is_wire_only(&self) -> bool {
        matches!(self, Self::WireOnly { .. })
    }

    #[inline]
    pub(crate) fn wire_codec_mask(&self) -> Option<crate::codec::WireCodecMask> {
        match self {
            Self::NativeOnly(_) => None,
            Self::WireOnly { codec_mask, .. } | Self::Dual { codec_mask, .. } => Some(*codec_mask),
        }
    }

    #[inline]
    pub(crate) fn native_kind(&self) -> Option<&HookKind> {
        match self {
            Self::NativeOnly(kind) | Self::Dual { native: kind, .. } => Some(kind),
            Self::WireOnly { .. } => None,
        }
    }

    #[inline]
    pub(crate) fn wire_kind(&self) -> Option<&HookKind> {
        match self {
            Self::WireOnly { hook, .. } | Self::Dual { wire: hook, .. } => Some(hook),
            Self::NativeOnly(_) => None,
        }
    }
}

/// Single authoritative listener entry shared across COW bucket snapshots.
pub(crate) struct HookEntry {
    #[cfg(feature = "experimental-foreign")]
    pub(crate) portable_generation: Option<crate::fiber::GenerationId>,
    pub(crate) id: ListenerRegistrationId,
    prepend: bool,
    global: bool,
    pub(crate) scope: Option<Arc<ScopeNode>>,
    pub(crate) once: bool,
    pub(crate) once_disposable: Option<Arc<crate::effect::OnceDisposableSlot>>,
    pub(crate) options: ListenerOptions,
    pub(crate) live: AtomicBool,
    pub(crate) lane: HookLane,
}

impl HookEntry {
    pub(crate) fn new(
        ctx: &Context,
        lane: HookLane,
        options: ListenerOptions,
        id: ListenerRegistrationId,
    ) -> Self {
        Self {
            #[cfg(feature = "experimental-foreign")]
            portable_generation: None,
            id,
            prepend: options.is_prepend(),
            global: options.is_global(),
            scope: ctx.scope.clone(),
            once: options.is_once(),
            once_disposable: options
                .is_once()
                .then(|| Arc::new(crate::effect::OnceDisposableSlot::default())),
            options,
            live: AtomicBool::new(true),
            lane,
        }
    }

    #[inline]
    pub(crate) fn is_eligible(&self, routing: &Routing) -> bool {
        match routing {
            Routing::Unscoped => true,
            Routing::Scoped(scope) => {
                self.global
                    || match (&self.scope, &scope.layer) {
                        (None, _) => true,
                        (Some(_), None) => false,
                        (Some(registration), Some(dispatch)) => dispatch.reaches(registration),
                    }
            }
        }
    }
}

/// Copy-on-write snapshot slice of live listener entries.
///
/// `Option<Arc<HookEntry>>` has the same pointer size as `Arc<HookEntry>` via
/// niche optimization, and storing a flat slice inside `Arc` allows `Arc::get_mut`
/// when dropping or consuming an unshared snapshot so each removed callback runs
/// under its own unwind boundary with a single heap allocation.
pub(crate) type HookSlice = Arc<[Option<Arc<HookEntry>>]>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PreflightLane {
    NativeOnly,
    Mixed,
    Wire(crate::codec::WireCodecId),
}

pub(crate) struct PreflightQuery<'a> {
    pub(crate) event: &'a EventName,
    pub(crate) contract: &'a EventContract,
    pub(crate) routing: &'a Routing,
    pub(crate) operation: EventOperation,
    pub(crate) selection: Option<&'a [ListenerRegistrationId]>,
    pub(crate) lane: PreflightLane,
}

pub(crate) struct PreflightSnapshot {
    pub(crate) hooks: HookSlice,
    pub(crate) wire_only_hook_count: usize,
    pub(crate) selected_indices: Option<Box<[usize]>>,
}

struct EventBucket {
    #[cfg(feature = "experimental-foreign")]
    epoch: NonZeroU32,
    hooks: HookSlice,
    index_by_id: HashMap<ListenerRegistrationId, usize>,
    wire_only_hook_count: usize,
    bucket_wire_codec_mask: crate::codec::WireCodecMask,
}

impl EventBucket {
    fn new(#[cfg(feature = "experimental-foreign")] epoch: NonZeroU32) -> Self {
        Self {
            #[cfg(feature = "experimental-foreign")]
            epoch,
            hooks: HookSlice::default(),
            index_by_id: HashMap::new(),
            wire_only_hook_count: 0,
            bucket_wire_codec_mask: crate::codec::WireCodecMask::ALL,
        }
    }

    fn recompute_wire_meta(&mut self) {
        let mut wire_only_count = 0usize;
        let mut mask = crate::codec::WireCodecMask::ALL;
        for entry in self.hooks.iter().flatten() {
            if entry.lane.is_wire_only() {
                wire_only_count += 1;
            }
            if let Some(codec_mask) = entry.lane.wire_codec_mask() {
                mask = mask.intersection(codec_mask);
            }
        }
        self.wire_only_hook_count = wire_only_count;
        self.bucket_wire_codec_mask = mask;
    }

    fn add(&mut self, entry: Arc<HookEntry>) {
        if entry.lane.is_wire_only() {
            self.wire_only_hook_count += 1;
        }
        if let Some(codec_mask) = entry.lane.wire_codec_mask() {
            self.bucket_wire_codec_mask = self.bucket_wire_codec_mask.intersection(codec_mask);
        }
        let id = entry.id.clone();
        let prepend = entry.prepend;
        let prev_len = self.hooks.len();
        let mut next = Vec::with_capacity(prev_len + 1);
        if prepend {
            for idx in self.index_by_id.values_mut() {
                *idx += 1;
            }
            self.index_by_id.insert(id, 0);
            next.push(Some(entry));
            next.extend(self.hooks.iter().cloned());
        } else {
            self.index_by_id.insert(id, prev_len);
            next.extend(self.hooks.iter().cloned());
            next.push(Some(entry));
        }
        self.hooks = Arc::from(next);
    }

    fn find_indexed(&self, id: &ListenerRegistrationId) -> Option<(usize, &Arc<HookEntry>)> {
        let &idx = self.index_by_id.get(id)?;
        let entry = self.hooks[idx].as_ref()?;
        Some((idx, entry))
    }

    #[cfg(feature = "experimental-foreign")]
    fn contains(&self, id: &ListenerRegistrationId) -> bool {
        self.index_by_id.contains_key(id)
    }

    fn remove_by_id(
        &mut self,
        id: &ListenerRegistrationId,
        require_live_swap: bool,
    ) -> Option<(Arc<HookEntry>, HookSlice)> {
        let &pos = self.index_by_id.get(id)?;
        let target = self.hooks[pos]
            .as_ref()
            .expect("matched entry is Some")
            .clone();
        if require_live_swap && !target.live.swap(false, Ordering::AcqRel) {
            return None;
        }
        self.index_by_id.remove(id);
        let mut next = Vec::with_capacity(self.hooks.len().saturating_sub(1));
        for (idx, slot) in self.hooks.iter().enumerate() {
            if idx != pos {
                let entry = slot.as_ref().expect("bucket slots are populated");
                self.index_by_id.insert(entry.id.clone(), next.len());
                next.push(slot.clone());
            }
        }
        let old_slice = std::mem::replace(&mut self.hooks, Arc::from(next));
        self.recompute_wire_meta();
        Some((target, old_slice))
    }

    fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }
}

#[derive(Default)]
struct PrefixHookTable {
    next_head: i64,
    next_tail: i64,
    entries: BTreeMap<i64, (String, Arc<HookEntry>)>,
    by_id: HashMap<ListenerRegistrationId, i64>,
}

impl PrefixHookTable {
    fn iter(&self) -> impl Iterator<Item = &(String, Arc<HookEntry>)> {
        self.entries.values()
    }

    fn insert(&mut self, prefix: String, entry: Arc<HookEntry>) {
        let seq = if entry.prepend {
            self.next_head = self
                .next_head
                .checked_sub(1)
                .expect("prefix hook head sequence exhausted");
            self.next_head
        } else {
            let seq = self.next_tail;
            self.next_tail = self
                .next_tail
                .checked_add(1)
                .expect("prefix hook tail sequence exhausted");
            seq
        };
        self.by_id.insert(entry.id.clone(), seq);
        self.entries.insert(seq, (prefix, entry));
    }

    fn remove_by_id(
        &mut self,
        id: &ListenerRegistrationId,
        require_live_swap: bool,
    ) -> Option<(String, Arc<HookEntry>)> {
        let &seq = self.by_id.get(id)?;
        if require_live_swap {
            let (_, entry) = self.entries.get(&seq)?;
            if !entry.live.swap(false, Ordering::AcqRel) {
                return None;
            }
        }
        self.by_id.remove(id);
        self.entries.remove(&seq)
    }
}

#[derive(Default)]
struct EventState {
    #[cfg(feature = "experimental-foreign")]
    next_epoch: u32,
    contracts: HashMap<EventName, EventContractBinding>,
    hooks: HashMap<EventName, EventBucket>,
    /// Prefix-matched wire-only listeners indexed by monotonic signed sequence
    /// so `prepend`, `append`, and `remove_by_id` run in `O(log H)` while empty
    /// tables short-circuit in `O(1)` with zero allocation.
    prefix_hooks: PrefixHookTable,
}

pub(crate) enum ClaimedUnregistration {
    None,
    Exact,
    WirePrefix(Box<str>),
}

#[derive(Default)]
pub(crate) struct EventStore {
    state: RwLock<EventState>,
    #[cfg(test)]
    overlap_probe: Mutex<Option<Arc<OverlapProbe>>>,
}

impl EventStore {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Return the atomic bitwise-AND codec mask across all eligible live
    /// `WireOnly` and `Dual` listeners matching `(event_name, routing)`
    /// (defaulting to `0xFF` when none are present) with zero heap allocation.
    pub(crate) fn wire_codec_mask_by_str(
        &self,
        event_name: &str,
        routing: &Routing,
    ) -> crate::codec::WireCodecMask {
        let state = self.state.read();
        let lookup = super::types::EventNameLookup::new(event_name);
        let mut mask = match routing {
            Routing::Unscoped => state
                .hooks
                .get(&lookup as &dyn super::types::EventNameKey)
                .map_or(crate::codec::WireCodecMask::ALL, |bucket| {
                    bucket.bucket_wire_codec_mask
                }),
            Routing::Scoped(_) => {
                let mut scoped_mask = crate::codec::WireCodecMask::ALL;
                if let Some(bucket) = state.hooks.get(&lookup as &dyn super::types::EventNameKey) {
                    for entry in bucket.hooks.iter().flatten() {
                        if entry.is_eligible(routing)
                            && let Some(codec_mask) = entry.lane.wire_codec_mask()
                        {
                            scoped_mask = scoped_mask.intersection(codec_mask);
                        }
                    }
                }
                scoped_mask
            }
        };
        for (prefix, entry) in state.prefix_hooks.iter() {
            if event_name.starts_with(prefix.as_str()) && entry.is_eligible(routing) {
                let codec_mask = entry
                    .lane
                    .wire_codec_mask()
                    .expect("prefix hook carries a wire_codec_mask");
                mask = mask.intersection(codec_mask);
            }
        }
        mask
    }

    fn bind_locked(
        state: &mut EventState,
        name: &EventName,
        contract: &EventContract,
    ) -> Result<(), ()> {
        if matches!(contract, EventContract::Wire) {
            return Ok(());
        }
        match state.contracts.get_mut(name) {
            Some(bound) => bound.bind(contract),
            None => {
                let mut binding = EventContractBinding::default();
                binding.bind(contract)?;
                state.contracts.insert(name.clone(), binding);
                Ok(())
            }
        }
    }

    fn add_reserved(
        &self,
        name: &EventName,
        contract: &EventContract,
        hook: &mut Option<HookEntry>,
    ) -> Result<(), crate::gated::PublishRefused> {
        let mut state = self.state.write();
        Self::bind_locked(&mut state, name, contract).map_err(|()| crate::gated::PublishRefused)?;
        let hook = Arc::new(hook.take().expect("HookPublish runs at most once"));
        if let Some(bucket) = state.hooks.get_mut(name) {
            bucket.add(hook);
            return Ok(());
        }
        #[cfg(feature = "experimental-foreign")]
        let epoch = {
            state.next_epoch = state
                .next_epoch
                .checked_add(1)
                .expect("event list epochs exhausted");
            NonZeroU32::new(state.next_epoch).expect("checked_add from >= 0 produces non-zero")
        };
        let mut bucket = EventBucket::new(
            #[cfg(feature = "experimental-foreign")]
            epoch,
        );
        bucket.add(hook);
        state.hooks.insert(name.clone(), bucket);
        Ok(())
    }

    pub(crate) fn remove(&self, name: &EventName, id: &ListenerRegistrationId) -> bool {
        let removed = {
            let mut state = self.state.write();
            let Some(bucket) = state.hooks.get_mut(name) else {
                return false;
            };
            let Some(removed) = bucket.remove_by_id(id, true) else {
                return false;
            };
            if bucket.is_empty() {
                state.hooks.remove(name);
                if name.is_transient() {
                    state.contracts.remove(name);
                }
            }
            removed
        };
        // The test probe runs only after the store lock is released. It can
        // therefore overlap lifecycle cleanup without introducing a lock edge.
        #[cfg(test)]
        reach_overlap_probe(self, OverlapProbePoint::AfterRemoval, name);
        drop(removed);
        true
    }

    fn add_prefix_reserved(
        &self,
        prefix: &str,
        hook: &mut Option<HookEntry>,
    ) -> Result<(), crate::gated::PublishRefused> {
        let mut state = self.state.write();
        let hook = Arc::new(hook.take().expect("HookPrefixPublish runs at most once"));
        state.prefix_hooks.insert(prefix.to_owned(), hook);
        Ok(())
    }

    pub(crate) fn remove_prefix(&self, id: &ListenerRegistrationId) -> bool {
        let removed = {
            let mut state = self.state.write();
            let Some(removed) = state.prefix_hooks.remove_by_id(id, true) else {
                return false;
            };
            removed
        };
        drop(removed);
        true
    }

    /// Claim execution of a snapshotted listener entry.
    ///
    /// - Persistent listeners (`!once`) check `entry.live` lock-free.
    /// - `once` listeners atomically CAS `entry.live` from `true` to `false`;
    ///   the winner synchronously COW-removes the entry and recomputes
    ///   `(wire_only_hook_count, bucket_wire_codec_mask)` under the write lock.
    pub(crate) fn claim_entry(
        &self,
        name: &EventName,
        entry: &HookEntry,
    ) -> (bool, ClaimedUnregistration) {
        if !entry.once {
            return (
                entry.live.load(Ordering::Acquire),
                ClaimedUnregistration::None,
            );
        }
        if entry
            .live
            .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return (false, ClaimedUnregistration::None);
        }
        if let Some(slot) = &entry.once_disposable {
            slot.reclaim();
        }
        if matches!(entry.lane.wire_kind(), Some(HookKind::WirePrefix { .. })) {
            let removed = {
                let mut state = self.state.write();
                state.prefix_hooks.remove_by_id(&entry.id, false)
            };
            let unreg = match removed {
                Some((prefix, removed_entry)) => {
                    drop(removed_entry);
                    ClaimedUnregistration::WirePrefix(prefix.into_boxed_str())
                }
                None => ClaimedUnregistration::Exact,
            };
            return (true, unreg);
        }
        let removed = {
            let mut state = self.state.write();
            let Some(bucket) = state.hooks.get_mut(name) else {
                return (true, ClaimedUnregistration::Exact);
            };
            let removed = bucket.remove_by_id(&entry.id, false);
            if bucket.is_empty() {
                state.hooks.remove(name);
                if name.is_transient() {
                    state.contracts.remove(name);
                }
            }
            removed
        };
        drop(removed);
        (true, ClaimedUnregistration::Exact)
    }

    #[cfg(feature = "experimental-foreign")]
    pub(crate) fn emit_candidate(
        &self,
        name: &EventName,
        contract: &EventContract,
        epoch: Option<NonZeroU32>,
        index: usize,
    ) -> Option<(NonZeroU32, usize, ListenerRegistrationId)> {
        let state = self.state.read();
        let bucket = state.hooks.get(name)?;
        if epoch.is_some_and(|epoch| epoch != bucket.epoch)
            || !state
                .contracts
                .get(name)
                .is_some_and(|bound| bound.matches(contract))
        {
            return None;
        }
        let entry = bucket.hooks.get(index)?.as_ref()?;
        Some((bucket.epoch, bucket.hooks.len(), entry.id.clone()))
    }

    #[cfg(feature = "experimental-foreign")]
    pub(crate) fn contains_listener(
        &self,
        name: &EventName,
        contract: &EventContract,
        id: &ListenerRegistrationId,
    ) -> bool {
        let state = self.state.read();
        state
            .contracts
            .get(name)
            .is_some_and(|bound| bound.matches(contract))
            && state
                .hooks
                .get(name)
                .is_some_and(|bucket| bucket.contains(id))
    }

    fn validate_and_snapshot(
        bucket: Option<&EventBucket>,
        prefix_hooks: &PrefixHookTable,
        query: &PreflightQuery<'_>,
    ) -> Result<PreflightSnapshot, DispatchError> {
        let mut eligible_wire_codec_mask = crate::codec::WireCodecMask::ALL;
        let mut check_eligible_entry = |entry: &HookEntry| -> Result<(), DispatchError> {
            match query.lane {
                PreflightLane::NativeOnly => {
                    if entry.lane.native_kind().is_none() {
                        return Ok(());
                    }
                }
                PreflightLane::Mixed => {}
                PreflightLane::Wire(_) => {
                    if entry.lane.wire_kind().is_none() {
                        return Ok(());
                    }
                    let codec_mask = entry
                        .lane
                        .wire_codec_mask()
                        .expect("wire-capable HookLane carries a wire_codec_mask");
                    eligible_wire_codec_mask = eligible_wire_codec_mask.intersection(codec_mask);
                }
            }
            if !entry.lane.supports(query.operation) {
                return Err(DispatchError::IncompatibleRole {
                    operation: query.operation,
                    role: entry.lane.role(),
                });
            }
            Ok(())
        };

        if let Some(ids) = query.selection {
            let Some(bucket) = bucket else {
                return Ok(PreflightSnapshot {
                    hooks: HookSlice::default(),
                    wire_only_hook_count: 0,
                    selected_indices: Some(Box::from([])),
                });
            };
            let mut indices = Vec::with_capacity(ids.len());
            for id in ids {
                if let Some((idx, entry)) = bucket.find_indexed(id)
                    && !indices.contains(&idx)
                {
                    check_eligible_entry(entry)?;
                    indices.push(idx);
                }
            }
            return Ok(PreflightSnapshot {
                hooks: bucket.hooks.clone(),
                wire_only_hook_count: bucket.wire_only_hook_count,
                selected_indices: Some(indices.into_boxed_slice()),
            });
        }

        // Single-pass scan over `prefix_hooks`: O(1) zero-allocation skip when
        // empty, on pure-native dispatch, or when no prefix matches.
        let mut matched_prepend: Vec<&Arc<HookEntry>> = Vec::new();
        let mut matched_append: Vec<&Arc<HookEntry>> = Vec::new();
        if !matches!(query.lane, PreflightLane::NativeOnly) {
            let event_name = query.event.as_str();
            for (prefix, entry) in prefix_hooks.iter() {
                if event_name.starts_with(prefix.as_str()) {
                    if entry.prepend {
                        matched_prepend.push(entry);
                    } else {
                        matched_append.push(entry);
                    }
                }
            }
        }
        let matching_prefix_count = matched_prepend.len() + matched_append.len();

        if let Some(bucket) = bucket {
            for entry in bucket.hooks.iter().flatten() {
                if entry.is_eligible(query.routing) {
                    check_eligible_entry(entry)?;
                }
            }
        }

        for entry in matched_prepend.iter().chain(matched_append.iter()) {
            if entry.is_eligible(query.routing) {
                check_eligible_entry(entry)?;
            }
        }

        if let PreflightLane::Wire(incoming_codec) = query.lane
            && !eligible_wire_codec_mask.contains(incoming_codec)
        {
            return Err(DispatchError::WireCodecUnsupported {
                incoming_codec,
                bucket_codec_mask: eligible_wire_codec_mask,
            });
        }

        if matching_prefix_count == 0 {
            return match bucket {
                Some(bucket) => Ok(PreflightSnapshot {
                    hooks: bucket.hooks.clone(),
                    wire_only_hook_count: bucket.wire_only_hook_count,
                    selected_indices: None,
                }),
                None => Ok(PreflightSnapshot {
                    hooks: HookSlice::default(),
                    wire_only_hook_count: 0,
                    selected_indices: None,
                }),
            };
        }

        let exact_len = bucket.map_or(0, |b| b.hooks.len());
        let mut merged = Vec::with_capacity(exact_len + matching_prefix_count);
        for entry in matched_prepend {
            merged.push(Some(entry.clone()));
        }
        if let Some(bucket) = bucket {
            merged.extend(bucket.hooks.iter().cloned());
        }
        for entry in matched_append {
            merged.push(Some(entry.clone()));
        }

        let exact_wire_only = bucket.map_or(0, |b| b.wire_only_hook_count);
        Ok(PreflightSnapshot {
            hooks: Arc::from(merged),
            wire_only_hook_count: exact_wire_only + matching_prefix_count,
            selected_indices: None,
        })
    }

    /// Read-fast-path / write-fallback preflight.
    ///
    /// - Under `read()`: validates already-bound contracts, atomically checks
    ///   `(bucket_wire_codec_mask & incoming_codec_bit) != 0` for wire
    ///   dispatches, validates listener roles, and clones `Arc<[_]>` with
    ///   zero `Vec` allocations and zero per-hook cloning when no prefix hooks
    ///   match.
    /// - Under `write()` (cold fallback only): binds an unbound non-transient
    ///   lane contract and re-validates under the write guard.
    pub(crate) fn preflight(
        &self,
        query: PreflightQuery<'_>,
    ) -> Result<PreflightSnapshot, DispatchError> {
        let name = query.event;
        let contract = query.contract;
        // 1. Read fast path
        {
            let state = self.state.read();
            if matches!(contract, EventContract::Wire) {
                return Self::validate_and_snapshot(
                    state.hooks.get(name),
                    &state.prefix_hooks,
                    &query,
                );
            }
            if let Some(bound) = state.contracts.get(name) {
                if bound.conflicts(contract) {
                    return Err(name.dispatch_mismatch());
                }
                if bound.matches(contract) {
                    return Self::validate_and_snapshot(
                        state.hooks.get(name),
                        &state.prefix_hooks,
                        &query,
                    );
                }
            } else if name.is_transient() && !state.hooks.contains_key(name) {
                return Self::validate_and_snapshot(None, &state.prefix_hooks, &query);
            }
        }

        // 2. Write fallback (cold first dispatch on an unbound lane)
        let mut state = self.state.write();
        if !name.is_transient() || state.hooks.contains_key(name) {
            Self::bind_locked(&mut state, name, contract).map_err(|()| name.dispatch_mismatch())?;
        }
        Self::validate_and_snapshot(state.hooks.get(name), &state.prefix_hooks, &query)
    }
}

pub(crate) struct HookPublish {
    pub(crate) store: Arc<EventStore>,
    pub(crate) event: EventName,
    pub(crate) contract: EventContract,
    pub(crate) hook: Option<HookEntry>,
}

impl PublishStep for HookPublish {
    type Output = ();
    type Error = PublishRefused;

    fn publish(&mut self) -> std::result::Result<(), crate::gated::PublishRefused> {
        // Leave a refused callback with the caller, which drops it after
        // releasing the generation gate and cleanup journal.
        self.store
            .add_reserved(&self.event, &self.contract, &mut self.hook)
    }
}

pub(crate) struct HookPrefixPublish {
    pub(crate) store: Arc<EventStore>,
    pub(crate) prefix: String,
    pub(crate) hook: Option<HookEntry>,
}

impl PublishStep for HookPrefixPublish {
    type Output = ();
    type Error = PublishRefused;

    fn publish(&mut self) -> std::result::Result<(), crate::gated::PublishRefused> {
        self.store.add_prefix_reserved(&self.prefix, &mut self.hook)
    }
}

#[cfg(all(test, feature = "experimental-foreign"))]
mod transient_contract_tests {
    use super::*;
    #[cfg(not(target_family = "wasm"))]
    use crate::test_harness as harness;
    use std::convert::Infallible;

    struct TransientEvent;

    impl Event for TransientEvent {
        const NAME: &'static str = "transient-test";
        const TRANSIENT_NAMED_CONTRACT: bool = true;
        type Args = ();
        type Output = ();
    }

    crate::test_harness::cordis_test! {
    async fn transient_contracts_follow_live_listener_lists() {
        let root = Context::new();
        let generation = root.fiber().capture_generation().unwrap();
        let event = "transient-test/unique";
        let emit =
            || root.emit_named_in_generation::<TransientEvent>(event.into(), (), None, &generation);
        let register = |options| {
            root.on_dynamic_named_in_generation::<TransientEvent, _, _, _, _, _, _>(
                event.into(),
                |_, ()| async { Ok::<_, Infallible>(None) },
                |_, (), _| async { Ok::<_, Infallible>(()) },
                options,
                &generation,
            )
            .unwrap()
        };
        let name = EventName::foreign::<TransientEvent>(event.into());
        let is_bound = || root.root.events.state.read().contracts.contains_key(&name);

        emit().await.unwrap().unwrap();
        assert!(!is_bound());
        let first = register(ListenerOptions::default());
        let last = register(ListenerOptions::default().once());
        assert!(is_bound());
        assert!(first.remove());
        assert!(is_bound());
        emit().await.unwrap().unwrap();
        assert!(!last.remove());
        assert!(!is_bound());
        assert!(register(ListenerOptions::default()).remove());
        assert!(!is_bound());
    }
    }
}

#[cfg(test)]
mod refusal_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Bound;
    struct Conflict;

    impl Event for Bound {
        const NAME: &'static str = "event-refused-callback-drop";
        type Args = ();
        type Output = ();
    }

    impl Event for Conflict {
        const NAME: &'static str = Bound::NAME;
        type Args = u32;
        type Output = ();
    }

    struct DropProbe(Arc<crate::fiber::Fiber>, Arc<AtomicBool>);

    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.1.store(
                self.0.service_mutation_gate.try_lock().is_some()
                    && self.0.disposables.try_lock().is_some(),
                Ordering::Relaxed,
            );
        }
    }

    #[test]
    fn contract_refusal_drops_callback_outside_lifecycle_locks() {
        let root = Context::new();
        let _listener = root
            .on::<Bound, _>(crate::event::observer_sync(|_, ()| {
                Ok::<_, std::convert::Infallible>(())
            }))
            .unwrap();
        let dropped_unlocked = Arc::new(AtomicBool::new(false));
        let probe = DropProbe(root.fiber().clone(), dropped_unlocked.clone());
        let result = root.on::<Conflict, _>(crate::event::observer_sync(move |_, _: u32| {
            let _ = &probe;
            Ok::<_, std::convert::Infallible>(())
        }));
        assert!(matches!(
            result,
            Err(super::super::types::ListenerRegistrationError::EventContractMismatch { .. })
        ));
        assert!(dropped_unlocked.load(Ordering::Relaxed));
    }

    #[test]
    fn prefix_remove_refuses_entry_already_claimed_before_table_cleanup() {
        let root = Context::new();
        let reg = root
            .on_wire_prefix_with(
                "pref/",
                crate::codec::WireCodecMask::ALL,
                |_, _, _| async { Ok::<_, std::convert::Infallible>(None) },
                ListenerOptions::default().once(),
            )
            .unwrap();
        {
            let state = root.root.events.state.read();
            let (_, entry) = state
                .prefix_hooks
                .iter()
                .next()
                .expect("prefix entry exists");
            assert!(entry.live.swap(false, Ordering::AcqRel));
        }
        assert!(!reg.remove());
    }

    #[test]
    fn selected_preflight_snapshot_deduplicates_repeated_registration_ids_in_order() {
        let root = Context::new();
        let reg_a = root
            .on::<Bound, _>(crate::event::observer_sync(|_, ()| {
                Ok::<_, std::convert::Infallible>(())
            }))
            .unwrap();
        let reg_b = root
            .on::<Bound, _>(crate::event::observer_sync(|_, ()| {
                Ok::<_, std::convert::Infallible>(())
            }))
            .unwrap();
        let selection = [
            reg_b.id.clone(),
            reg_a.id.clone(),
            reg_b.id.clone(),
            reg_a.id.clone(),
        ];
        let event = EventName::from_static(Bound::NAME);
        let contract = EventContract::of::<Bound>();
        let snapshot = root
            .root
            .events
            .preflight(PreflightQuery {
                event: &event,
                contract: &contract,
                operation: EventOperation::Emit,
                routing: &Routing::Unscoped,
                selection: Some(&selection),
                lane: PreflightLane::NativeOnly,
            })
            .expect("selected preflight succeeds");
        assert_eq!(
            snapshot.selected_indices.as_deref(),
            Some(&[1usize, 0usize][..]),
            "selected dispatch must preserve first-appearance order while invoking each listener at most once"
        );
    }
}
