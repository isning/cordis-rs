//! Exact Loader occurrence binding and live-update reservation handling.

use super::*;

/// Loader-owned lifecycle authority shared with the unchanged JavaScript Loader face.
#[derive(Clone, Default)]
pub struct V8ManagedLoaderBridge {
    state: Arc<Mutex<Option<ManagedLoaderState>>>,
    next_live_update: Arc<AtomicU64>,
}

struct ManagedLoaderState {
    binding: Arc<()>,
    load: ManagedLoad,
    _catalog: PreparedTargetCatalog,
    entries: BTreeMap<String, (EntryId, PluginEntry)>,
    live_updates: BTreeMap<String, PendingManagedUpdate>,
}

struct PendingManagedUpdate {
    binding: Arc<()>,
    id: String,
    entry_id: EntryId,
    declaration: PluginEntry,
    update: ManagedLiveUpdate,
}

impl std::fmt::Debug for V8ManagedLoaderBridge {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("V8ManagedLoaderBridge")
            .finish_non_exhaustive()
    }
}

impl V8ManagedLoaderBridge {
    /// Publish the exact managed occurrence set after Loader startup admission.
    pub fn bind(
        &self,
        load: ManagedLoad,
        catalog: PreparedTargetCatalog,
        entries: BTreeMap<String, (EntryId, PluginEntry)>,
    ) {
        let previous = {
            let mut state = self.state.lock();
            state.replace(ManagedLoaderState {
                binding: Arc::new(()),
                load,
                _catalog: catalog,
                entries,
                live_updates: BTreeMap::new(),
            })
        };
        drop(previous);
    }

    pub(crate) async fn begin_update(
        &self,
        id: &str,
        config: serde_json::Value,
    ) -> Result<String, ManagedMutationError> {
        let (binding, load, entry_id, mut declaration) = {
            let state = self.state.lock();
            let state = state.as_ref().ok_or(ManagedMutationError::Disposed)?;
            let (entry_id, declaration) = state
                .entries
                .get(id)
                .ok_or(ManagedMutationError::Unresolved)?;
            (
                state.binding.clone(),
                state.load.clone(),
                entry_id.clone(),
                declaration.clone(),
            )
        };
        declaration.config = config;
        let current = load
            .entry(&entry_id)
            .ok_or(ManagedMutationError::Conflict)?;
        let update = current.begin_live_update(declaration.clone()).await?;
        let token = cordis_core::__internal::fetch_checked_add_one_u64(
            &self.next_live_update,
            Ordering::Relaxed,
        )
        .ok_or(ManagedMutationError::Conflict)?
        .to_string();
        let mut state = self.state.lock();
        let state = state.as_mut().ok_or(ManagedMutationError::Disposed)?;
        if !Arc::ptr_eq(&binding, &state.binding) {
            return Err(ManagedMutationError::Conflict);
        }
        state.live_updates.insert(
            token.clone(),
            PendingManagedUpdate {
                binding,
                id: id.to_owned(),
                entry_id,
                declaration,
                update,
            },
        );
        Ok(token)
    }

    pub(crate) fn finish_update(&self, token: &str) -> Result<(), ManagedMutationError> {
        let pending = {
            let mut state = self.state.lock();
            let state = state.as_mut().ok_or(ManagedMutationError::Disposed)?;
            let pending = state
                .live_updates
                .remove(token)
                .ok_or(ManagedMutationError::Conflict)?;
            if !Arc::ptr_eq(&pending.binding, &state.binding) {
                return Err(ManagedMutationError::Conflict);
            }
            pending
        };
        let PendingManagedUpdate {
            binding,
            id,
            entry_id,
            declaration,
            update,
        } = pending;
        update.commit()?;
        self.publish_committed_update(&binding, id, entry_id, declaration)
    }

    fn publish_committed_update(
        &self,
        binding: &Arc<()>,
        id: String,
        entry_id: EntryId,
        declaration: PluginEntry,
    ) -> Result<(), ManagedMutationError> {
        let mut state = self.state.lock();
        let state = state.as_mut().ok_or(ManagedMutationError::Disposed)?;
        if !Arc::ptr_eq(binding, &state.binding) {
            return Err(ManagedMutationError::Conflict);
        }
        state.entries.insert(id, (entry_id, declaration));
        Ok(())
    }

    pub(crate) fn abort_update(&self, token: &str) -> Result<(), ManagedMutationError> {
        let update = {
            let mut state = self.state.lock();
            let state = state.as_mut().ok_or(ManagedMutationError::Disposed)?;
            state
                .live_updates
                .remove(token)
                .ok_or(ManagedMutationError::Conflict)?
        };
        drop(update);
        Ok(())
    }

    pub(super) fn cancel_updates(&self) {
        let updates = {
            let mut state = self.state.lock();
            state.as_mut().map(|state| {
                // Invalidate begin_update calls still waiting for a reservation.
                state.binding = Arc::new(());
                std::mem::take(&mut state.live_updates)
            })
        };
        drop(updates);
    }
}
