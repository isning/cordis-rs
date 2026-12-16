//! Core Registry and child Fiber lifecycle projections for the V8 host.

use super::*;

#[op2(fast)]
pub(super) fn op_registry_identity_new(state: &mut OpState, root_projection: u32) -> u32 {
    let state = state.borrow_mut::<DomainState>();
    state.next_registry_identity = state
        .next_registry_identity
        .checked_add(1)
        .expect("Registry identity projection overflow");
    let projection = state.next_registry_identity;
    state.registry_identities.insert(
        projection,
        RegistryIdentityRecord {
            identity: fresh_foreign_registry_identity(),
            root_projection,
        },
    );
    projection
}

#[op2(fast)]
pub(super) fn op_registry_identity_live(state: &mut OpState, registry_identity: u32) -> bool {
    let state = state.borrow::<DomainState>();
    registry_has_live_child(state, registry_identity)
}

fn registry_has_live_child(state: &DomainState, registry_identity: u32) -> bool {
    state
        .child_records
        .values()
        .any(|child| child.registry_identity == registry_identity && child_is_live(child))
        || state.pending_child_records.values().any(|child| {
            child.registry_identity == registry_identity
                && child.handle.state() != FiberState::Disposed
        })
}

#[op2(fast)]
pub(super) fn op_registry_identity_exists(state: &mut OpState, registry_identity: u32) -> bool {
    state
        .borrow::<DomainState>()
        .registry_identities
        .contains_key(&registry_identity)
}

#[op2(fast)]
pub(super) fn op_registry_identity_resolve(
    state: &mut OpState,
    root_projection: u32,
    registry_identity: u32,
) -> u32 {
    let state = state.borrow::<DomainState>();
    let Some(record) = state.registry_identities.get(&registry_identity) else {
        return 0;
    };
    if record.root_projection != root_projection {
        return 0;
    }
    let Some(resolved) = resolve_registry_identity(state, root_projection, record.identity) else {
        return 0;
    };
    state
        .registry_identities
        .iter()
        .find_map(|(projection, record)| {
            (record.root_projection == root_projection && record.identity == resolved)
                .then_some(*projection)
        })
        .unwrap_or(0)
}

#[op2(fast)]
pub(super) fn op_registry_identity_replace(
    state: &mut OpState,
    root_projection: u32,
    source_identity: u32,
    target_identity: u32,
) -> u32 {
    let state = state.borrow_mut::<DomainState>();
    let (source, target) = match (
        state.registry_identities.get(&source_identity),
        state.registry_identities.get(&target_identity),
    ) {
        (Some(source), Some(target))
            if source.root_projection == root_projection
                && target.root_projection == root_projection =>
        {
            (source.identity, target.identity)
        }
        _ => return 0,
    };
    let Some(resolved_source) = replace_registry_alias(state, root_projection, source, target)
    else {
        return 0;
    };
    let resolved_projection = state
        .registry_identities
        .iter()
        .find_map(|(projection, record)| {
            (record.root_projection == root_projection && record.identity == resolved_source)
                .then_some(*projection)
        })
        .unwrap_or(0);
    for identity in state
        .child_records
        .values_mut()
        .map(|child| &mut child.registry_identity)
        .chain(
            state
                .pending_child_records
                .values_mut()
                .map(|child| &mut child.registry_identity),
        )
    {
        if *identity == source_identity || *identity == resolved_projection {
            *identity = target_identity;
        }
    }
    resolved_projection
}

#[op2(fast)]
pub(super) fn op_registry_identity_release_if_empty(
    state: &mut OpState,
    registry_identity: u32,
) -> bool {
    let state = state.borrow_mut::<DomainState>();
    if registry_has_live_child(state, registry_identity) {
        return false;
    }
    let Some(identity) = state.registry_identities.get(&registry_identity) else {
        return false;
    };
    if registry_identity_referenced(state, identity.root_projection, identity.identity) {
        return false;
    }
    state
        .registry_identities
        .remove(&registry_identity)
        .is_some()
}

#[op2(fast)]
pub(super) fn op_registry_size(state: &mut OpState, root_projection: u32) -> u32 {
    let state = state.borrow::<DomainState>();
    state
        .registry_identities
        .iter()
        .filter(|(identity, record)| {
            record.root_projection == root_projection && registry_has_live_child(state, **identity)
        })
        .count()
        .try_into()
        .expect("Registry size exceeds u32")
}

#[op2]
#[serde]
pub(super) fn op_registry_fibers(state: &mut OpState, registry_identity: u32) -> Vec<u64> {
    let state = state.borrow::<DomainState>();
    if !state.registry_identities.contains_key(&registry_identity) {
        return Vec::new();
    }
    let mut fibers: Vec<_> = state
        .child_records
        .iter()
        .filter_map(|(child, record)| {
            (child_is_live(record) && record.registry_identity == registry_identity)
                .then_some(*child)
        })
        .collect();
    fibers.extend(
        state
            .pending_child_records
            .iter()
            .filter_map(|(child, record)| {
                (record.registry_identity == registry_identity
                    && record.handle.state() != FiberState::Disposed)
                    .then_some(*child)
            }),
    );
    fibers.sort_unstable();
    fibers
}

// Each argument is supplied by the child admission boundary.
#[allow(clippy::too_many_arguments)]
fn start_child(
    state: &mut OpState,
    origin: ChildOrigin,
    root_projection: u32,
    registry_identity: u32,
    name: String,
    inject: Vec<String>,
    loader_plan: bool,
    realms: Option<BTreeMap<String, String>>,
) -> u64 {
    let parent_child = match &origin {
        ChildOrigin::Explicit(_) => None,
        ChildOrigin::Foreign { parent, .. } => Some(*parent),
    };
    let identity = {
        let state = state.borrow::<DomainState>();
        let Some(record) = state.registry_identities.get(&registry_identity) else {
            return 0;
        };
        if record.root_projection != root_projection {
            return 0;
        }
        record.identity
    };
    let (activation_tx, activation_rx) = mpsc::sync_channel(1);
    let (result_tx, result_rx) = mpsc::sync_channel(1);
    let activated = Arc::new(AtomicBool::new(false));
    let closes = state.borrow::<DomainState>().closed_child_instances.clone();
    let activation_signals = Arc::new(ChildActivationSignals::default());
    let executor = Arc::new(ChildExecutor {
        activation: activation_tx.clone(),
        activated: activated.clone(),
        activation_signals: activation_signals.clone(),
        closes,
    });
    let inject = inject.into_iter().fold(InjectSpec::none(), |spec, name| {
        cordis_core::__internal::require_executor_local(
            spec,
            ServiceName::new(name),
            service_contract(),
        )
    });
    let plugin = ForeignPlugin::new(name.clone(), executor.clone()).with_inject(inject);
    let definition = Plugin::prepare(&plugin, ()).expect("ChildExecutor preparation is infallible");
    let prepared =
        PreparedPlugin::from_input(plugin, definition).with_foreign_registry_identity(identity);
    let deferred = realms.is_some();
    let ownership =
        if let (Some(realms), ChildOrigin::Foreign { context, parent }) = (realms, &origin) {
            let domain = state.borrow_mut::<DomainState>();
            let Some(generation) = domain.effect_generations.get(parent) else {
                return 0;
            };
            let owner = generation.group.clone();
            domain
                .child_realms
                .retain(|_, realm| realm.upgrade().is_some());
            let realms = realms
                .into_iter()
                .map(|(name, token)| {
                    let key = (root_projection, token);
                    let realm = domain
                        .child_realms
                        .get(&key)
                        .and_then(|realm| realm.upgrade())
                        .unwrap_or_else(|| {
                            let realm = context.new_service_realm();
                            domain.child_realms.insert(
                                key,
                                cordis_core::__internal::downgrade_service_realm(&realm),
                            );
                            realm
                        });
                    (name, realm)
                })
                .collect();
            Some((owner, realms))
        } else {
            None
        };
    let loader_key = name.clone();
    detach_completion(async move {
        let result: std::result::Result<ChildSpawnCompletion, String> = match origin {
            ChildOrigin::Explicit(context) if loader_plan => {
                async {
                    let mut builder = cordis_loader::LoadPlanBuilder::new();
                    let mut entry = cordis_loader::PluginEntry::new(Value::Null);
                    entry.key = Some(loader_key);
                    builder
                        .add_plugin(None, entry)
                        .map_err(|error| error.to_string())?;
                    let plan = builder.finish().map_err(|error| error.to_string())?;
                    let prepared = parking_lot::Mutex::new(Some(prepared));
                    let resolver = |_request: cordis_loader::resolver::PluginRequest<'_>| {
                        Ok::<_, std::convert::Infallible>(prepared.lock().take())
                    };
                    let outcome = plan.load(&context, &resolver).await;
                    outcome
                        .fiber_handles()
                        .next()
                        .cloned()
                        .map(|handle| ChildSpawnCompletion {
                            handle,
                            failed: false,
                        })
                        .ok_or_else(|| format!("Loader plan failed: {:?}", outcome.entries()))
                }
                .await
            }
            ChildOrigin::Explicit(context) => {
                spawn_prepared_retaining_initial_failure(&context, prepared)
                    .await
                    .map(|outcome| match outcome {
                        RetainedSpawnOutcome::Ready(handle) => ChildSpawnCompletion {
                            handle,
                            failed: false,
                        },
                        RetainedSpawnOutcome::Failed { handle, .. } => ChildSpawnCompletion {
                            handle,
                            failed: true,
                        },
                    })
                    .map_err(|error| error.to_string())
            }
            ChildOrigin::Foreign { context, .. } if deferred => {
                let (owner, realms) = ownership.expect("deferred child ownership checked");
                context
                    .admit_child(prepared, owner, realms)
                    .await
                    .map(|handle| ChildSpawnCompletion {
                        handle,
                        failed: false,
                    })
                    .map_err(|error| error.to_string())
            }
            ChildOrigin::Foreign { context, .. } => context
                .spawn_child(prepared)
                .await
                .map(|outcome| match outcome {
                    ForeignChildSpawnOutcome::Ready(handle) => ChildSpawnCompletion {
                        handle,
                        failed: false,
                    },
                    ForeignChildSpawnOutcome::Failed { handle, .. } => ChildSpawnCompletion {
                        handle,
                        failed: true,
                    },
                })
                .map_err(|error| error.to_string()),
        };
        if let Err(error) = &result
            && !activated.load(Ordering::Acquire)
        {
            let _ = activation_tx.send(ChildStart::Failed(error.clone()));
            activation_signals.ready.notify_waiters();
        }
        let _ = result_tx.send(result);
    });
    let mut admitted_handle = None;
    let pending_handle = if deferred {
        let Ok(Ok(completion)) = result_rx.recv() else {
            return 0;
        };
        match activation_rx.try_recv() {
            Ok(ChildStart::Activated {
                context,
                effects,
                outcome,
            }) => {
                admitted_handle = Some(completion.handle);
                Err((context, effects, outcome))
            }
            Err(mpsc::TryRecvError::Empty) => Ok(completion.handle),
            _ => return 0,
        }
    } else {
        loop {
            match activation_rx.try_recv() {
                Ok(ChildStart::Activated {
                    context,
                    effects,
                    outcome,
                }) => break Err((context, effects, outcome)),
                Ok(ChildStart::Failed(_)) | Err(mpsc::TryRecvError::Disconnected) => return 0,
                Ok(_) => return 0,
                Err(mpsc::TryRecvError::Empty) => {}
            }
            match result_rx.try_recv() {
                Ok(Ok(completion)) if !completion.failed => {
                    // A delivered Pending occurrence can start loading before
                    // this receiver sees it. Keep its handle and activation
                    // receiver together for the pending-to-active handoff.
                    break Ok(completion.handle);
                }
                Ok(_) | Err(mpsc::TryRecvError::Disconnected) => return 0,
                Err(mpsc::TryRecvError::Empty) => std::thread::yield_now(),
            }
        }
    };
    let (context, effects, outcome) = match pending_handle {
        Ok(handle) => {
            let state = state.borrow_mut::<DomainState>();
            let owner_instance = state.active_instance;
            state.next_child = if state.next_child == 0 {
                1_u64 << 63
            } else {
                state
                    .next_child
                    .checked_add(1)
                    .expect("child handle overflow")
            };
            let child = state.next_child;
            state.fiber_projection_for(&handle.id());
            state.pending_child_records.insert(
                child,
                PendingChildRecord {
                    owner_instance,
                    parent_child,
                    registry_identity,
                    root_projection,
                    activation: Arc::new(Mutex::new(activation_rx)),
                    executor,
                    name,
                    handle,
                },
            );
            state.created_child_fibers += 1;
            return child;
        }
        Err(active) => active,
    };
    let fiber = match context.fiber_projection() {
        Ok(fiber) => fiber,
        Err(_) => return 0,
    };
    {
        let state = state.borrow_mut::<DomainState>();
        let owner_instance = state.active_instance;
        state.next_child = if state.next_child == 0 {
            1_u64 << 63
        } else {
            state
                .next_child
                .checked_add(1)
                .expect("child handle overflow")
        };
        let child = state.next_child;
        // Official Fiber uids are allocated in child creation order.  The
        // embedding parent is not a JavaScript-visible child and therefore
        // must not consume this projection namespace.
        state.fiber_projection_for(fiber.fiber_id());
        let previous = state.insert_foreign_context(child, context.clone(), fiber, root_projection);
        assert!(previous.is_none(), "child foreign Context collision");
        let direct_effect_bridge = Arc::new(AtomicBool::new(false));
        let (external_events, _) = state.child_external_effect_bridge();
        state.effect_generations.insert(
            child,
            ForeignEffectGeneration {
                generation: context.generation_handle(),
                group: effects,
                target: EffectDispatchTarget::Child {
                    events: executor.activation.clone(),
                    external_events,
                    direct: Arc::clone(&direct_effect_bridge),
                },
                dispatch_batch: Arc::new(EffectDispatchBatch::default()),
                sync_activation_failure: false,
            },
        );
        state.child_records.insert(
            child,
            ChildRecord {
                owner_instance,
                parent_child,
                registry_identity,
                context,
                activation: Arc::new(Mutex::new(activation_rx)),
                outcome: Some(outcome),
                result: (!deferred).then_some(result_rx),
                last_error: None,
                executor,
                name,
                handle: admitted_handle,
                effect_close_started: false,
                direct_effect_bridge,
                pending_effect_terminal: None,
            },
        );
        state.created_child_fibers += 1;
        child
    }
}

#[op2]
#[bigint]
pub(super) fn op_context_child_start_explicit(
    state: &mut OpState,
    handle: u32,
    registry_identity: u32,
    #[string] name: String,
    #[serde] inject: Vec<String>,
    loader_plan: bool,
) -> u64 {
    let (origin, root_projection) = {
        let state = state.borrow::<DomainState>();
        let Some(record) = state.handles.get(&handle) else {
            return 0;
        };
        (record.context.clone(), record.root_projection)
    };
    start_child(
        state,
        ChildOrigin::Explicit(origin),
        root_projection,
        registry_identity,
        name,
        inject,
        loader_plan,
        None,
    )
}

#[op2]
#[bigint]
pub(super) fn op_context_child_start_foreign(
    state: &mut OpState,
    #[bigint] instance: u64,
    registry_identity: u32,
    #[string] name: String,
    #[serde] inject: Vec<String>,
    loader_plan: bool,
    #[serde] realms: Option<BTreeMap<String, String>>,
) -> u64 {
    let (origin, root_projection) = {
        let state = state.borrow::<DomainState>();
        let Some(record) = state.foreign_contexts.get(&instance) else {
            return 0;
        };
        (record.context.clone(), record.root_projection)
    };
    start_child(
        state,
        ChildOrigin::Foreign {
            context: origin,
            parent: instance,
        },
        root_projection,
        registry_identity,
        name,
        inject,
        loader_plan,
        realms,
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
enum ChildActivationAdmission {
    Activated,
    Disposed,
    Failed,
}

#[op2]
#[serde]
pub(super) async fn op_context_child_wait_activation(
    state: Rc<RefCell<OpState>>,
    #[bigint] child: u64,
) -> ChildActivationAdmission {
    let (receiver, signals, handle) = {
        let state = state.borrow();
        let domain = state.borrow::<DomainState>();
        if domain.child_records.contains_key(&child) {
            return ChildActivationAdmission::Activated;
        }
        let Some(record) = domain.pending_child_records.get(&child) else {
            return ChildActivationAdmission::Failed;
        };
        (
            Arc::clone(&record.activation),
            Arc::clone(&record.executor.activation_signals),
            record.handle.clone(),
        )
    };
    // A pending child may stay unactivated for its entire lifetime. Its
    // executor keeps the activation sender alive through terminal disposal.
    let start = loop {
        let notified = signals.ready.notified();
        let event = receiver.lock().try_recv();
        match event {
            Ok(event) => break event,
            Err(mpsc::TryRecvError::Disconnected) => return ChildActivationAdmission::Failed,
            Err(mpsc::TryRecvError::Empty) => {
                tokio::select! {
                    _ = notified => {}
                    _ = cordis_core::__internal::wait_foreign_dispose_claimed(&handle) => {
                        // Release an activation that races this wait. The permit
                        // survives until the instance starts waiting for apply.
                        signals.cancelled.notify_one();
                        return ChildActivationAdmission::Disposed;
                    }
                }
            }
        }
    };
    let ChildStart::Activated {
        context,
        effects,
        outcome,
    } = start
    else {
        return if cordis_core::__internal::foreign_dispose_claimed(&handle) {
            ChildActivationAdmission::Disposed
        } else {
            ChildActivationAdmission::Failed
        };
    };
    let mut op_state = state.borrow_mut();
    let domain = op_state.borrow_mut::<DomainState>();
    let Some(pending) = domain.pending_child_records.remove(&child) else {
        return if cordis_core::__internal::foreign_dispose_claimed(&handle) {
            ChildActivationAdmission::Disposed
        } else {
            ChildActivationAdmission::Failed
        };
    };
    if cordis_core::__internal::foreign_dispose_claimed(&pending.handle) {
        let _ = outcome.send(Err(ChildApplyError(
            "child Fiber disposed before apply".into(),
        )));
        domain.pending_child_records.insert(child, pending);
        return ChildActivationAdmission::Disposed;
    }
    let fiber = match context.fiber_projection() {
        Ok(fiber) => fiber,
        Err(_) => {
            domain.pending_child_records.insert(child, pending);
            return ChildActivationAdmission::Failed;
        }
    };
    domain.insert_foreign_context(child, context.clone(), fiber, pending.root_projection);
    let direct_effect_bridge = Arc::new(AtomicBool::new(false));
    let (external_events, _) = domain.child_external_effect_bridge();
    domain.effect_generations.insert(
        child,
        ForeignEffectGeneration {
            generation: context.generation_handle(),
            group: effects,
            target: EffectDispatchTarget::Child {
                events: pending.executor.activation.clone(),
                external_events,
                direct: Arc::clone(&direct_effect_bridge),
            },
            dispatch_batch: Arc::new(EffectDispatchBatch::default()),
            sync_activation_failure: false,
        },
    );
    domain.child_records.insert(
        child,
        ChildRecord {
            owner_instance: pending.owner_instance,
            parent_child: pending.parent_child,
            registry_identity: pending.registry_identity,
            context,
            activation: pending.activation,
            outcome: Some(outcome),
            result: None,
            last_error: None,
            executor: pending.executor,
            name: pending.name,
            handle: Some(pending.handle),
            effect_close_started: false,
            direct_effect_bridge,
            pending_effect_terminal: None,
        },
    );
    ChildActivationAdmission::Activated
}

#[op2]
pub(super) async fn op_context_child_ready(
    state: Rc<RefCell<OpState>>,
    #[bigint] child: u64,
) -> u8 {
    let handle = {
        let state = state.borrow();
        state
            .borrow::<DomainState>()
            .child_records
            .get(&child)
            .and_then(|record| record.handle.clone())
    };
    let Some(handle) = handle else {
        return fiber_state_index(FiberState::Disposed);
    };
    fiber_state_index(handle.ready().await.unwrap_or_else(|_| handle.state()))
}

#[op2]
pub(super) async fn op_context_child_finish(
    state: Rc<RefCell<OpState>>,
    #[bigint] child: u64,
) -> bool {
    settle_child(state, child).await
}

#[op2(fast)]
pub(super) fn op_context_child_fail_begin(
    state: &mut OpState,
    #[bigint] child: u64,
    #[string] diagnostic: String,
) -> bool {
    let state = state.borrow_mut::<DomainState>();
    let Some(record) = state.child_records.get_mut(&child) else {
        return false;
    };
    let Some(outcome) = record.outcome.take() else {
        return false;
    };
    record.direct_effect_bridge.store(true, Ordering::Release);
    record.pending_effect_terminal = None;
    record.last_error = Some(diagnostic.clone());
    let _ = outcome.send(Err(ChildApplyError(diagnostic)));
    true
}

#[op2(fast)]
pub(super) fn op_context_child_fail_finish(state: &mut OpState, #[bigint] child: u64) -> bool {
    if state
        .borrow::<DomainState>()
        .child_records
        .get(&child)
        .is_some_and(|record| record.handle.is_some() && record.result.is_none())
    {
        return true;
    }

    let result = {
        let state = state.borrow_mut::<DomainState>();
        state
            .child_records
            .get_mut(&child)
            .and_then(|record| record.result.take())
    };
    let Some(result) = result else {
        return false;
    };
    let Ok(Ok(completion)) = result.recv() else {
        return false;
    };
    if !completion.failed {
        return false;
    }
    let state = state.borrow_mut::<DomainState>();
    let Some(record) = state.child_records.get_mut(&child) else {
        return false;
    };
    record.handle = Some(completion.handle);
    true
}

#[op2(fast)]
pub(super) fn op_context_child_effect_close_begin(
    state: &mut OpState,
    #[bigint] child: u64,
) -> bool {
    let state = state.borrow_mut::<DomainState>();
    let Some(record) = state.child_records.get_mut(&child) else {
        return false;
    };
    if record.effect_close_started {
        return true;
    }
    record.direct_effect_bridge.store(true, Ordering::Release);
    let Some(generation) = state.effect_generations.get(&child) else {
        return false;
    };
    let group = generation.group.clone();
    let events = record.executor.activation.clone();
    record.effect_close_started = true;
    record.pending_effect_terminal = None;
    detach_completion(async move {
        let report = group.close().await;
        let failures = report
            .failures()
            .iter()
            .map(|failure| failure.diagnostic().to_owned())
            .collect();
        let _ = events.send(ChildStart::EffectsClosed { failures });
    });
    true
}

#[op2(fast)]
pub(super) fn op_context_child_effect_count(state: &mut OpState, #[bigint] child: u64) -> u32 {
    state
        .borrow::<DomainState>()
        .effect_callbacks
        .values()
        .filter(|handle| handle.owner == GuestResourceOwner::Foreign(child))
        .count()
        .try_into()
        .expect("child Effect count exceeds u32")
}

#[op2]
#[serde]
pub(super) async fn op_context_child_effect_step(
    state: Rc<RefCell<OpState>>,
    #[bigint] child: u64,
) -> ChildEffectStep {
    let buffered_terminal = {
        let mut op_state = state.borrow_mut();
        op_state
            .borrow_mut::<DomainState>()
            .child_records
            .get_mut(&child)
            .and_then(|record| record.pending_effect_terminal.take())
    };
    if let Some(event) = buffered_terminal {
        return match event {
            ChildStart::EffectsClosed { failures } => ChildEffectStep {
                done: true,
                tokens: Vec::new(),
                failures,
                error: None,
            },
            ChildStart::Failed(error) => ChildEffectStep {
                done: true,
                tokens: Vec::new(),
                failures: Vec::new(),
                error: Some(error),
            },
            ChildStart::Activated { .. } => ChildEffectStep {
                done: true,
                tokens: Vec::new(),
                failures: Vec::new(),
                error: Some("unexpected child activation while draining Effects".into()),
            },
            ChildStart::EffectClaim { .. } => ChildEffectStep {
                done: true,
                tokens: Vec::new(),
                failures: Vec::new(),
                error: Some("unexpected buffered Effect claim".into()),
            },
        };
    }

    let receiver = {
        let state = state.borrow();
        state
            .borrow::<DomainState>()
            .child_records
            .get(&child)
            .map(|record| Arc::clone(&record.activation))
    };
    let Some(receiver) = receiver else {
        return ChildEffectStep {
            done: true,
            tokens: Vec::new(),
            failures: Vec::new(),
            error: Some("child Effect bridge is absent".into()),
        };
    };

    enum BlockingEffectStep {
        Claims {
            claims: Vec<(u32, tokio::sync::oneshot::Sender<ChildApplyOutcome>)>,
            trailing: Option<ChildStart>,
        },
        Terminal(Option<ChildStart>),
    }

    let step = tokio::task::spawn_blocking(move || {
        let event = receiver.lock().recv().ok();
        match event {
            Some(ChildStart::EffectClaim {
                token,
                dispatch_batch,
                outcome,
            }) => {
                let expected = dispatch_batch.wait_all_dispatched();
                let mut claims = vec![(token, outcome)];
                let mut trailing = None;
                while claims.len() < expected {
                    match receiver.lock().recv() {
                        Ok(ChildStart::EffectClaim { token, outcome, .. }) => {
                            claims.push((token, outcome));
                        }
                        Ok(other) => {
                            trailing = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                BlockingEffectStep::Claims { claims, trailing }
            }
            other => BlockingEffectStep::Terminal(other),
        }
    })
    .await
    .unwrap_or(BlockingEffectStep::Terminal(None));

    match step {
        BlockingEffectStep::Claims { claims, trailing } => {
            let tokens = claims.iter().map(|(token, _)| *token).collect();
            let mut state = state.borrow_mut();
            let domain = state.borrow_mut::<DomainState>();
            if let Some(trailing_event) = trailing
                && let Some(record) = domain.child_records.get_mut(&child)
            {
                record.pending_effect_terminal = Some(trailing_event);
            }
            domain.child_effect_replies.extend(
                claims
                    .into_iter()
                    .map(|(token, reply)| (token, (child, reply))),
            );
            ChildEffectStep {
                done: false,
                tokens,
                failures: Vec::new(),
                error: None,
            }
        }
        BlockingEffectStep::Terminal(Some(ChildStart::EffectsClosed { failures })) => {
            ChildEffectStep {
                done: true,
                tokens: Vec::new(),
                failures,
                error: None,
            }
        }
        BlockingEffectStep::Terminal(Some(ChildStart::Failed(error))) => ChildEffectStep {
            done: true,
            tokens: Vec::new(),
            failures: Vec::new(),
            error: Some(error),
        },
        BlockingEffectStep::Terminal(Some(ChildStart::Activated { .. })) => ChildEffectStep {
            done: true,
            tokens: Vec::new(),
            failures: Vec::new(),
            error: Some("unexpected child activation while draining Effects".into()),
        },
        BlockingEffectStep::Terminal(Some(ChildStart::EffectClaim { .. }))
        | BlockingEffectStep::Terminal(None) => ChildEffectStep {
            done: true,
            tokens: Vec::new(),
            failures: Vec::new(),
            error: Some("child Effect bridge closed".into()),
        },
    }
}

#[op2]
pub(super) fn op_context_child_effect_resolve(
    state: &mut OpState,
    #[bigint] child: u64,
    #[serde] tokens: Vec<u32>,
    #[serde] outcomes: Vec<GuestEffectOutcome>,
) -> bool {
    if tokens.len() != outcomes.len() {
        return false;
    }
    let state = state.borrow_mut::<DomainState>();
    for (token, outcome) in tokens.into_iter().zip(outcomes) {
        let Some((owner, reply)) = state.child_effect_replies.remove(&token) else {
            return false;
        };
        if owner != child {
            state.child_effect_replies.insert(token, (owner, reply));
            return false;
        }
        let result = if outcome.failed {
            Err(ChildApplyError(outcome.diagnostic))
        } else {
            Ok(())
        };
        let _ = reply.send(result);
    }
    true
}

fn child_change(record: &ChildRecord) -> PreparedChange {
    let plugin = ForeignPlugin::new(record.name.clone(), record.executor.clone());
    let definition = Plugin::prepare(&plugin, ()).expect("ChildExecutor preparation is infallible");
    PreparedChange::from_input::<ForeignPlugin<ChildExecutor>>(definition)
}

#[op2]
#[serde]
pub(super) fn op_context_child_operation_check(
    state: &mut OpState,
    #[bigint] child: u64,
    operation: u8,
    registry_identity: u32,
) -> ChildOperationStartOutcome {
    let state = state.borrow::<DomainState>();
    let Some(record) = state.child_records.get(&child) else {
        return ChildOperationStartOutcome {
            started: false,
            error: Some("cannot create effect on inactive context".into()),
        };
    };
    let Some(handle) = record.handle.as_ref() else {
        return ChildOperationStartOutcome {
            started: false,
            error: Some("child Fiber is still settling".into()),
        };
    };
    if operation == 0 && handle.state() == FiberState::Failed {
        return ChildOperationStartOutcome {
            started: false,
            error: record
                .last_error
                .clone()
                .or_else(|| Some("child Fiber apply failed".into())),
        };
    }
    if handle.state() == FiberState::Disposed || record.outcome.is_some() || record.result.is_some()
    {
        return ChildOperationStartOutcome {
            started: false,
            error: Some("cannot create effect on inactive context".into()),
        };
    }
    if operation == 2 {
        let Some(identity) = state.registry_identities.get(&registry_identity) else {
            return ChildOperationStartOutcome {
                started: false,
                error: Some("replacement Registry identity is absent".into()),
            };
        };
        if identity.root_projection
            != state
                .foreign_contexts
                .get(&child)
                .map_or(0, |context| context.root_projection)
        {
            return ChildOperationStartOutcome {
                started: false,
                error: Some("replacement Registry belongs to another Runtime".into()),
            };
        }
    }
    ChildOperationStartOutcome {
        started: true,
        error: None,
    }
}

#[op2]
#[serde]
pub(super) fn op_context_child_operation_start(
    state: &mut OpState,
    #[bigint] child: u64,
    operation: u8,
    registry_identity: u32,
) -> ChildOperationStartOutcome {
    let (handle, change, activation, activation_sender, activated, target_identity) = {
        let state = state.borrow::<DomainState>();
        let Some(record) = state.child_records.get(&child) else {
            return ChildOperationStartOutcome {
                started: false,
                error: Some("cannot create effect on inactive context".into()),
            };
        };
        let Some(handle) = record.handle.clone() else {
            return ChildOperationStartOutcome {
                started: false,
                error: Some("child Fiber is still settling".into()),
            };
        };
        if operation == 0 && handle.state() == FiberState::Failed {
            return ChildOperationStartOutcome {
                started: false,
                error: record
                    .last_error
                    .clone()
                    .or_else(|| Some("child Fiber apply failed".into())),
            };
        }
        if handle.state() == FiberState::Disposed
            || record.outcome.is_some()
            || record.result.is_some()
        {
            return ChildOperationStartOutcome {
                started: false,
                error: Some("cannot create effect on inactive context".into()),
            };
        }
        let target_identity = if operation == 2 {
            let Some(identity) = state.registry_identities.get(&registry_identity) else {
                return ChildOperationStartOutcome {
                    started: false,
                    error: Some("replacement Registry identity is absent".into()),
                };
            };
            if identity.root_projection
                != state
                    .foreign_contexts
                    .get(&child)
                    .map_or(0, |context| context.root_projection)
            {
                return ChildOperationStartOutcome {
                    started: false,
                    error: Some("replacement Registry belongs to another Runtime".into()),
                };
            }
            Some(identity.identity)
        } else {
            None
        };
        (
            handle,
            child_change(record),
            record.activation.clone(),
            record.executor.activation.clone(),
            record.executor.activated.clone(),
            target_identity,
        )
    };
    activated.store(false, Ordering::Release);

    let completion_handle = handle.clone();
    let (result_tx, result_rx) = mpsc::sync_channel(1);
    let failure_sender = activation_sender.clone();
    detach_completion(async move {
        let result = match operation {
            0 => handle
                .restart()
                .await
                .map(|()| completion_handle.clone())
                .map_err(|error| error.to_string()),
            1 => handle
                .update(change)
                .await
                .map(|_| completion_handle.clone())
                .map_err(|error| error.to_string()),
            2 => replace_foreign_registry_identity(
                &handle,
                change,
                target_identity.expect("replace validates its Registry identity"),
            )
            .await
            .map(|_| completion_handle.clone())
            .map_err(|error| error.to_string()),
            _ => unreachable!("the Host facade sends a known lifecycle operation"),
        };
        let result = match result {
            Ok(handle) => Ok(ChildSpawnCompletion {
                handle,
                failed: false,
            }),
            Err(_error)
                if activated.load(Ordering::Acquire)
                    && completion_handle.state() == FiberState::Failed =>
            {
                Ok(ChildSpawnCompletion {
                    handle: completion_handle,
                    failed: true,
                })
            }
            Err(error) => Err(error.to_string()),
        };
        if !activated.load(Ordering::Acquire) {
            // A veto or a transition to Pending can settle without calling apply.
            // The synchronous op still needs a reply to leave the activation wait.
            let error = match &result {
                Ok(_) => "child lifecycle operation settled without activating a generation".into(),
                Err(error) => error.clone(),
            };
            let _ = failure_sender.send(ChildStart::Failed(error));
        }
        let _ = result_tx.send(result);
    });

    let (context, effects, outcome) = match activation.lock().recv() {
        Ok(ChildStart::Activated {
            context,
            effects,
            outcome,
        }) => (context, effects, outcome),
        Ok(ChildStart::Failed(error)) => {
            return ChildOperationStartOutcome {
                started: false,
                error: Some(error),
            };
        }
        Err(_) => {
            return ChildOperationStartOutcome {
                started: false,
                error: Some("child Fiber activation failed".into()),
            };
        }
        Ok(_) => {
            return ChildOperationStartOutcome {
                started: false,
                error: Some("unexpected child Effect event".into()),
            };
        }
    };
    let fiber = match context.fiber_projection() {
        Ok(fiber) => fiber,
        Err(error) => {
            return ChildOperationStartOutcome {
                started: false,
                error: Some(error.to_string()),
            };
        }
    };
    let state = state.borrow_mut::<DomainState>();
    let root_projection = state
        .foreign_contexts
        .get(&child)
        .expect("a lifecycle operation keeps the child projection")
        .root_projection;
    state.retire_foreign_instance_resources(child);
    state.insert_foreign_context(child, context.clone(), fiber, root_projection);
    let direct_effect_bridge = Arc::new(AtomicBool::new(false));
    let (external_events, _) = state.child_external_effect_bridge();
    state.effect_generations.insert(
        child,
        ForeignEffectGeneration {
            generation: context.generation_handle(),
            group: effects,
            target: EffectDispatchTarget::Child {
                events: activation_sender,
                external_events,
                direct: Arc::clone(&direct_effect_bridge),
            },
            dispatch_batch: Arc::new(EffectDispatchBatch::default()),
            sync_activation_failure: false,
        },
    );
    let record = state
        .child_records
        .get_mut(&child)
        .expect("a lifecycle operation keeps the child record");
    record.context = context;
    record.outcome = Some(outcome);
    record.result = Some(result_rx);
    record.effect_close_started = false;
    record.pending_effect_terminal = None;
    record.direct_effect_bridge = direct_effect_bridge;
    if operation == 2 {
        record.registry_identity = registry_identity;
    }
    ChildOperationStartOutcome {
        started: true,
        error: None,
    }
}

async fn settle_child(state: Rc<RefCell<OpState>>, child: u64) -> bool {
    let (outcome, self_disposing) = {
        let mut op_state = state.borrow_mut();
        let state = op_state.borrow_mut::<DomainState>();
        let Some(record) = state.child_records.get_mut(&child) else {
            return false;
        };
        // A foreign callback may synchronously claim its own terminal
        // generation before returning its apply outcome.  Waiting for the
        // initial spawn handoff in that callback would wait for the callback
        // itself.  The core generation gate is the authority for this case:
        // commit the outcome, then let the core-owned terminal transaction
        // finish independently.
        (record.outcome.take(), record.context.dispose_claimed())
    };
    let Some(outcome) = outcome else {
        return false;
    };
    let _ = outcome.send(Ok(()));
    if self_disposing {
        return true;
    }
    if state
        .borrow()
        .borrow::<DomainState>()
        .child_records
        .get(&child)
        .is_some_and(|record| record.handle.is_some() && record.result.is_none())
    {
        return true;
    }
    let result = {
        let mut op_state = state.borrow_mut();
        let state = op_state.borrow_mut::<DomainState>();
        state
            .child_records
            .get_mut(&child)
            .and_then(|record| record.result.take())
    };
    let Some(result) = result else {
        return false;
    };
    let Ok(Ok(Ok(completion))) = tokio::task::spawn_blocking(move || result.recv()).await else {
        return false;
    };
    if completion.failed {
        return false;
    }
    let mut op_state = state.borrow_mut();
    let state = op_state.borrow_mut::<DomainState>();
    let record = state.child_records.get_mut(&child);
    let Some(record) = record else {
        return false;
    };
    record.handle = Some(completion.handle);
    record.last_error = None;
    true
}

#[op2(fast)]
pub(super) fn op_context_child_dispose_begin(state: &mut OpState, #[bigint] child: u64) -> bool {
    let domain = state.borrow::<DomainState>();
    if let Some(record) = domain.pending_child_records.get(&child) {
        return cordis_core::__internal::request_foreign_dispose(&record.handle);
    }
    domain
        .child_records
        .get(&child)
        .is_some_and(|record| record.context.request_dispose())
}

/// Claim the first already-dispatched core cleanup batch without yielding the
/// JavaScript job.  This preserves Cordis's public guarantee that concurrent
/// disposers have started when `Fiber::dispose()` returns its promise; the
/// claims and their ordering still come exclusively from the core EffectGroup.
#[op2]
#[serde]
pub(super) fn op_context_child_dispose_claimed(state: &mut OpState) -> Option<ChildDisposeStep> {
    let domain = state.borrow_mut::<DomainState>();
    let mut claims = Vec::new();
    if !domain.child_external_effect_pending.is_empty() {
        claims.push(domain.child_external_effect_pending.remove(0));
    } else {
        let receiver = domain.child_external_effect_rx.as_ref()?;
        let deadline = Instant::now() + std::time::Duration::from_millis(100);
        loop {
            if let Some(mut receiver) = receiver.try_lock()
                && let Ok(claim) = receiver.try_recv()
            {
                claims.push(claim);
                break;
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::yield_now();
        }
    }
    let expected = claims[0].dispatch_batch.wait_all_dispatched();
    let batch = Arc::clone(&claims[0].dispatch_batch);
    let owner = claims[0].child;
    let batch_deadline = Instant::now() + std::time::Duration::from_millis(100);
    while claims.len() < expected {
        let position = domain
            .child_external_effect_pending
            .iter()
            .position(|claim| Arc::ptr_eq(&claim.dispatch_batch, &batch));
        if let Some(position) = position {
            claims.push(domain.child_external_effect_pending.remove(position));
            continue;
        }
        let Some(receiver) = domain.child_external_effect_rx.as_ref() else {
            for claim in claims.into_iter().rev() {
                domain.child_external_effect_pending.insert(0, claim);
            }
            return None;
        };
        if let Some(mut receiver) = receiver.try_lock() {
            match receiver.try_recv() {
                Ok(claim) if Arc::ptr_eq(&claim.dispatch_batch, &batch) => {
                    claims.push(claim);
                    continue;
                }
                Ok(claim) => {
                    domain.child_external_effect_pending.push(claim);
                    continue;
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {}
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    for claim in claims.into_iter().rev() {
                        domain.child_external_effect_pending.insert(0, claim);
                    }
                    return None;
                }
            }
        }
        if Instant::now() >= batch_deadline {
            for claim in claims.into_iter().rev() {
                domain.child_external_effect_pending.insert(0, claim);
            }
            return None;
        }
        std::thread::yield_now();
    }
    let tokens = claims.iter().map(|claim| claim.token).collect();
    domain.child_effect_replies.extend(
        claims
            .into_iter()
            .map(|claim| (claim.token, (claim.child, claim.outcome))),
    );
    Some(ChildDisposeStep {
        done: false,
        child: Some(owner),
        tokens,
        outcome: None,
    })
}

#[op2]
#[serde]
pub(super) async fn op_context_child_dispose_step(
    state: Rc<RefCell<OpState>>,
    #[bigint] child: u64,
) -> ChildDisposeStep {
    let pending = state
        .borrow()
        .borrow::<DomainState>()
        .pending_child_records
        .get(&child)
        .map(|record| record.handle.clone());
    if let Some(handle) = pending {
        cordis_core::__internal::wait_foreign_dispose(&handle).await;
        return finish_child_dispose(&state, child);
    }
    let (context, receiver) = {
        let state = state.borrow();
        let domain = state.borrow::<DomainState>();
        (
            domain
                .child_records
                .get(&child)
                .map(|record| record.context.clone()),
            domain.child_external_effect_rx.as_ref().map(Arc::clone),
        )
    };
    let Some(context) = context else {
        return ChildDisposeStep {
            done: true,
            child: None,
            tokens: Vec::new(),
            outcome: Some(ChildDisposeOutcome {
                disposed: false,
                released_registry_identities: Vec::new(),
                released_children: Vec::new(),
            }),
        };
    };
    let Some(receiver) = receiver else {
        context.wait_dispose().await;
        return finish_child_dispose(&state, child);
    };

    let mut receiver = receiver.lock().await;
    let mut pending = {
        let mut op_state = state.borrow_mut();
        std::mem::take(
            &mut op_state
                .borrow_mut::<DomainState>()
                .child_external_effect_pending,
        )
    };
    let first = if pending.is_empty() {
        tokio::select! {
            _ = context.wait_dispose() => None,
            claim = receiver.recv() => claim,
        }
    } else {
        Some(pending.remove(0))
    };
    let Some(first) = first else {
        drop(receiver);
        return finish_child_dispose(&state, child);
    };

    let expected = first.dispatch_batch.wait_all_dispatched();
    let batch = Arc::clone(&first.dispatch_batch);
    let owner = first.child;
    let mut claims = vec![first];
    let mut deferred = Vec::new();
    for claim in pending {
        if claims.len() < expected && Arc::ptr_eq(&claim.dispatch_batch, &batch) {
            claims.push(claim);
        } else {
            deferred.push(claim);
        }
    }
    while claims.len() < expected {
        let Some(claim) = receiver.recv().await else {
            break;
        };
        if Arc::ptr_eq(&claim.dispatch_batch, &batch) {
            claims.push(claim);
        } else {
            deferred.push(claim);
        }
    }
    drop(receiver);

    let tokens = claims.iter().map(|claim| claim.token).collect();
    let mut op_state = state.borrow_mut();
    let domain = op_state.borrow_mut::<DomainState>();
    domain.child_external_effect_pending.extend(deferred);
    domain.child_effect_replies.extend(
        claims
            .into_iter()
            .map(|claim| (claim.token, (claim.child, claim.outcome))),
    );
    ChildDisposeStep {
        done: false,
        child: Some(owner),
        tokens,
        outcome: None,
    }
}

fn finish_child_dispose(state: &Rc<RefCell<OpState>>, child: u64) -> ChildDisposeStep {
    retire_child_projections(state.borrow_mut().borrow_mut::<DomainState>(), child)
}

pub(super) fn retire_child_projections(state: &mut DomainState, child: u64) -> ChildDisposeStep {
    if !state.child_records.contains_key(&child)
        && !state.pending_child_records.contains_key(&child)
    {
        return ChildDisposeStep {
            done: true,
            child: None,
            tokens: Vec::new(),
            outcome: Some(ChildDisposeOutcome {
                disposed: false,
                released_registry_identities: Vec::new(),
                released_children: Vec::new(),
            }),
        };
    }

    let mut released_children = vec![child];
    let mut cursor = 0;
    while cursor < released_children.len() {
        let parent = released_children[cursor];
        let descendants = state
            .child_records
            .iter()
            .filter_map(|(candidate, record)| {
                (record.parent_child == Some(parent) && record.context.dispose_complete())
                    .then_some(*candidate)
            })
            .chain(
                state
                    .pending_child_records
                    .iter()
                    .filter_map(|(candidate, record)| {
                        (record.parent_child == Some(parent)
                            && cordis_core::__internal::foreign_dispose_complete(&record.handle))
                        .then_some(*candidate)
                    }),
            )
            .collect::<Vec<_>>();
        for descendant in descendants {
            if !released_children.contains(&descendant) {
                released_children.push(descendant);
            }
        }
        cursor += 1;
    }
    released_children.sort_unstable();

    let registry_identities = released_children
        .iter()
        .filter_map(|child| {
            state
                .child_records
                .get(child)
                .map(|record| record.registry_identity)
                .or_else(|| {
                    state
                        .pending_child_records
                        .get(child)
                        .map(|record| record.registry_identity)
                })
        })
        .collect::<BTreeSet<_>>();
    for released in &released_children {
        if let Some(record) = state.pending_child_records.remove(released) {
            let _ = record
                .executor
                .activation
                .try_send(ChildStart::Failed("pending child Fiber disposed".into()));
            state.fiber_projections.remove(&record.handle.id());
        }
        state.remove_child_effect_resources(*released);
        state.child_records.remove(released);
        state.retire_foreign_instance_resources(*released);
    }

    let mut released_registry_identities = Vec::new();
    for registry_identity in registry_identities {
        let release_identity = !state
            .child_records
            .values()
            .any(|record| record.registry_identity == registry_identity)
            && !state.pending_child_records.values().any(|record| {
                record.registry_identity == registry_identity
                    && record.handle.state() != FiberState::Disposed
            })
            && state
                .registry_identities
                .get(&registry_identity)
                .is_none_or(|identity| {
                    !registry_identity_referenced(
                        state,
                        identity.root_projection,
                        identity.identity,
                    )
                });
        if release_identity {
            state.registry_identities.remove(&registry_identity);
            released_registry_identities.push(registry_identity);
        }
    }

    ChildDisposeStep {
        done: true,
        child: None,
        tokens: Vec::new(),
        outcome: Some(ChildDisposeOutcome {
            disposed: true,
            released_registry_identities,
            released_children,
        }),
    }
}

#[op2(fast)]
pub(super) fn op_child_projection_resources(
    state: &mut OpState,
    registry_runtimes: u32,
    child_fibers: u32,
    roots: u32,
) {
    let state = state.borrow_mut::<DomainState>();
    state.js_registry_runtime_projections = registry_runtimes as usize;
    state.js_child_fiber_projections = child_fibers as usize;
    state
        .child_realms
        .retain(|_, realm| realm.upgrade().is_some());
    state.js_root_context_projections = roots as usize;
}
