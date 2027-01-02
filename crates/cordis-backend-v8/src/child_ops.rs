//! Core Registry and child Fiber lifecycle projections for the V8 host.

use super::*;

#[op2(fast)]
pub(super) fn op_registry_identity_new(
    state: &mut OpState,
    root_projection: u32,
) -> Result<u32, deno_error::JsErrorBox> {
    let state = state.borrow_mut::<DomainState>();
    let projection = state
        .next_registry_identity
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("Registry identity projection overflow"))?;
    state.next_registry_identity = projection;
    state.insert_registry_identity(
        projection,
        RegistryIdentityRecord {
            identity: fresh_foreign_registry_identity(),
            root_projection,
        },
    );
    Ok(projection)
}

#[op2(fast)]
pub(super) fn op_registry_identity_live(state: &mut OpState, registry_identity: u32) -> bool {
    let state = state.borrow::<DomainState>();
    registry_has_live_child(state, registry_identity)
}

fn registry_has_live_child(state: &DomainState, registry_identity: u32) -> bool {
    state
        .children_by_registry_identity
        .get(&registry_identity)
        .is_some_and(|children| {
            children
                .iter()
                .any(|child| state.child_records.get(child).is_some_and(child_is_live))
        })
        || state
            .pending_by_registry_identity
            .get(&registry_identity)
            .is_some_and(|pending| {
                pending.iter().any(|child| {
                    state
                        .pending_child_records
                        .get(child)
                        .is_some_and(|record| record.handle.state() != FiberState::Disposed)
                })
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
        .registry_projection_by_key
        .get(&(root_projection, resolved))
        .copied()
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
        .registry_projection_by_key
        .get(&(root_projection, resolved_source))
        .copied();
    state.migrate_children_registry_identity(source_identity, target_identity);
    if let Some(proj) = resolved_projection
        && proj != source_identity
    {
        state.migrate_children_registry_identity(proj, target_identity);
    }
    resolved_projection.unwrap_or(0)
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
    state.remove_registry_identity(registry_identity).is_some()
}

#[op2(fast)]
pub(super) fn op_registry_size(
    state: &mut OpState,
    root_projection: u32,
) -> Result<u32, deno_error::JsErrorBox> {
    let state = state.borrow::<DomainState>();
    let count = state
        .registries_by_root
        .get(&root_projection)
        .map_or(0, |identities| {
            identities
                .iter()
                .filter(|identity| registry_has_live_child(state, **identity))
                .count()
        });
    u32::try_from(count).map_err(|_| deno_error::JsErrorBox::generic("Registry size exceeds u32"))
}

#[op2]
#[serde]
pub(super) fn op_registry_fibers(state: &mut OpState, registry_identity: u32) -> Vec<u64> {
    let state = state.borrow::<DomainState>();
    if !state.registry_identities.contains_key(&registry_identity) {
        return Vec::new();
    }
    let mut fibers = Vec::new();
    if let Some(children) = state.children_by_registry_identity.get(&registry_identity) {
        fibers.extend(
            children
                .iter()
                .copied()
                .filter(|child| state.child_records.get(child).is_some_and(child_is_live)),
        );
    }
    if let Some(pending) = state.pending_by_registry_identity.get(&registry_identity) {
        fibers.extend(pending.iter().copied().filter(|child| {
            state
                .pending_child_records
                .get(child)
                .is_some_and(|record| record.handle.state() != FiberState::Disposed)
        }));
    }
    fibers.sort_unstable();
    fibers
}

struct ChildStartRequest {
    origin: ChildOrigin,
    root_projection: u32,
    registry_identity: u32,
    name: String,
    inject: Vec<String>,
    loader_plan: bool,
    realms: Option<BTreeMap<String, String>>,
}

fn check_child_inject_permissions(
    state: &OpState,
    inject: &[String],
) -> Result<(), deno_error::JsErrorBox> {
    for service in inject {
        crate::permissions::check_sandbox_scoped_permission(state, "service:call", service)?;
    }
    Ok(())
}

fn allocate_child_id(state: &mut DomainState) -> Result<u64, deno_error::JsErrorBox> {
    let next = if state.next_child == 0 {
        1_u64 << 63
    } else {
        state
            .next_child
            .checked_add(1)
            .ok_or_else(|| deno_error::JsErrorBox::generic("child handle overflow"))?
    };
    state.next_child = next;
    Ok(next)
}

fn start_child(
    state: &mut OpState,
    request: ChildStartRequest,
) -> Result<u64, deno_error::JsErrorBox> {
    check_child_inject_permissions(state, &request.inject)?;
    let ChildStartRequest {
        origin,
        root_projection,
        registry_identity,
        name,
        inject,
        loader_plan,
        realms,
    } = request;
    let parent_child = match &origin {
        ChildOrigin::Explicit(_) => None,
        ChildOrigin::Foreign { parent, .. } => Some(*parent),
    };
    let identity = {
        let state = state.borrow::<DomainState>();
        let Some(record) = state.registry_identities.get(&registry_identity) else {
            return Ok(0);
        };
        if record.root_projection != root_projection {
            return Ok(0);
        }
        record.identity
    };
    let activation = ChildActivationQueue::new();
    let result_slot = ChildResultSlot::new();
    let result_guard = ChildResultSlotGuard::new(Arc::clone(&result_slot), Arc::clone(&activation));
    let activated = Arc::new(AtomicBool::new(false));
    let closes = state.borrow::<DomainState>().closed_child_instances.clone();
    let executor = Arc::new(ChildExecutor {
        activation: Arc::clone(&activation),
        activated: Arc::clone(&activated),
        closes,
    });
    let inject = inject
        .into_iter()
        .fold(InjectSpec::none(), |spec, svc_name| {
            cordis_core::__internal::require_executor_local(
                spec,
                ServiceName::new(svc_name),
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
                return Ok(0);
            };
            let owner = generation.group.clone();
            domain
                .child_realms
                .retain(|_, realm| realm.upgrade().is_some());
            let mut resolved_realms = Vec::with_capacity(realms.len());
            for (name, token) in realms {
                let key = (root_projection, token);
                let realm = match domain
                    .child_realms
                    .get(&key)
                    .and_then(|realm| realm.upgrade())
                {
                    Some(existing) => existing,
                    None => {
                        let Ok(realm) = context.new_service_realm() else {
                            return Ok(0);
                        };
                        domain.child_realms.insert(
                            key,
                            cordis_core::__internal::downgrade_service_realm(&realm),
                        );
                        realm
                    }
                };
                resolved_realms.push((name, realm));
            }
            Some((owner, resolved_realms))
        } else {
            None
        };
    let loader_key = name.clone();
    let worker_activation = Arc::clone(&activation);
    let worker_activated = Arc::clone(&activated);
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
            && !worker_activated.load(Ordering::Acquire)
        {
            let _ = worker_activation.send(ChildStart::Failed(error.clone()));
        }
        result_guard.complete(result);
    });
    let mut admitted_handle = None;
    let pending_handle = if deferred {
        let Some(Ok(completion)) = result_slot.recv_blocking() else {
            return Ok(0);
        };
        match activation.try_recv() {
            Some(ChildStart::Activated {
                context,
                effects,
                outcome,
            }) => {
                admitted_handle = Some(completion.handle);
                Err((context, effects, outcome))
            }
            None => Ok(completion.handle),
            Some(_) => return Ok(0),
        }
    } else {
        let Some(initial) = activation.wait_initial_or_result(&result_slot) else {
            return Ok(0);
        };
        initial
    };
    let (context, effects, outcome) = match pending_handle {
        Ok(handle) => {
            let state = state.borrow_mut::<DomainState>();
            let owner_instance = state.active_instance;
            state.fiber_projection_for(&handle.id())?;
            let child = allocate_child_id(state)?;
            state.insert_pending_child_record(
                child,
                PendingChildRecord {
                    owner_instance,
                    parent_child,
                    registry_identity,
                    root_projection,
                    activation,
                    executor,
                    name,
                    handle,
                },
            );
            state.created_child_fibers = state.created_child_fibers.saturating_add(1);
            return Ok(child);
        }
        Err(active) => active,
    };
    let fiber = match context.fiber_projection() {
        Ok(fiber) => fiber,
        Err(_) => return Ok(0),
    };
    {
        let state = state.borrow_mut::<DomainState>();
        let owner_instance = state.active_instance;
        state.fiber_projection_for(fiber.fiber_id())?;
        let child = allocate_child_id(state)?;
        let previous =
            state.insert_foreign_context(child, context.clone(), fiber, root_projection)?;
        assert!(previous.is_none(), "child foreign Context collision");
        let direct_effect_bridge = Arc::new(AtomicBool::new(false));
        let external_events = state.child_external_effect_bridge();
        state.effect_generations.insert(
            child,
            ForeignEffectGeneration {
                generation: context.generation_handle(),
                group: effects,
                target: EffectDispatchTarget::Child {
                    events: Arc::clone(&executor.activation),
                    external_events,
                    direct: Arc::clone(&direct_effect_bridge),
                },
                dispatch_batch: Arc::new(EffectDispatchBatch::default()),
                sync_activation_failure: false,
            },
        );
        state.insert_child_record(
            child,
            ChildRecord {
                owner_instance,
                parent_child,
                registry_identity,
                context,
                activation,
                outcome: Some(outcome),
                result: (!deferred).then_some(result_slot),
                last_error: None,
                executor,
                name,
                handle: admitted_handle,
                effect_close_started: false,
                direct_effect_bridge,
                pending_effect_terminal: None,
            },
        );
        state.created_child_fibers = state.created_child_fibers.saturating_add(1);
        Ok(child)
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
) -> Result<u64, deno_error::JsErrorBox> {
    check_child_inject_permissions(state, &inject)?;
    let (origin, root_projection) = {
        let state = state.borrow::<DomainState>();
        let Some(record) = state.handles.get(&handle) else {
            return Ok(0);
        };
        (record.context.clone(), record.root_projection)
    };
    start_child(
        state,
        ChildStartRequest {
            origin: ChildOrigin::Explicit(origin),
            root_projection,
            registry_identity,
            name,
            inject,
            loader_plan,
            realms: None,
        },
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
) -> Result<u64, deno_error::JsErrorBox> {
    check_child_inject_permissions(state, &inject)?;
    let (origin, root_projection) = {
        let state = state.borrow::<DomainState>();
        let Some(record) = state.foreign_contexts.get(&instance) else {
            return Ok(0);
        };
        (record.context.clone(), record.root_projection)
    };
    start_child(
        state,
        ChildStartRequest {
            origin: ChildOrigin::Foreign {
                context: origin,
                parent: instance,
            },
            root_projection,
            registry_identity,
            name,
            inject,
            loader_plan,
            realms,
        },
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum ChildActivationAdmission {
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
    let (activation, handle) = {
        let state = state.borrow();
        let domain = state.borrow::<DomainState>();
        if domain.child_records.contains_key(&child) {
            return ChildActivationAdmission::Activated;
        }
        let Some(record) = domain.pending_child_records.get(&child) else {
            return ChildActivationAdmission::Failed;
        };
        (Arc::clone(&record.activation), record.handle.clone())
    };
    let start = tokio::select! {
        maybe_event = activation.recv_async() => {
            match maybe_event {
                Some(event) => event,
                None => return ChildActivationAdmission::Failed,
            }
        }
        () = cordis_core::__internal::wait_foreign_dispose_claimed(&handle) => {
            activation.cancel();
            return ChildActivationAdmission::Disposed;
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
    let Some(pending) = domain.remove_pending_child_record(child) else {
        let _ = outcome.send(Err(ChildApplyError(
            "child Fiber disposed before apply".into(),
        )));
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
        domain.insert_pending_child_record(child, pending);
        return ChildActivationAdmission::Disposed;
    }
    let fiber = match context.fiber_projection() {
        Ok(fiber) => fiber,
        Err(error) => {
            let _ = outcome.send(Err(ChildApplyError(error.to_string())));
            domain.insert_pending_child_record(child, pending);
            return ChildActivationAdmission::Failed;
        }
    };
    if let Err(error) =
        domain.insert_foreign_context(child, context.clone(), fiber, pending.root_projection)
    {
        let _ = outcome.send(Err(ChildApplyError(error.to_string())));
        domain.insert_pending_child_record(child, pending);
        return ChildActivationAdmission::Failed;
    }
    let direct_effect_bridge = Arc::new(AtomicBool::new(false));
    let external_events = domain.child_external_effect_bridge();
    domain.effect_generations.insert(
        child,
        ForeignEffectGeneration {
            generation: context.generation_handle(),
            group: effects,
            target: EffectDispatchTarget::Child {
                events: Arc::clone(&pending.executor.activation),
                external_events,
                direct: Arc::clone(&direct_effect_bridge),
            },
            dispatch_batch: Arc::new(EffectDispatchBatch::default()),
            sync_activation_failure: false,
        },
    );
    domain.insert_child_record(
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
    let Some(Ok(completion)) = result.recv_blocking() else {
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
    let events = Arc::clone(&record.executor.activation);
    record.effect_close_started = true;
    record.pending_effect_terminal = None;
    let mut close_fut = Box::pin(async move {
        let report = group.close().await;
        report
            .failures()
            .iter()
            .map(|failure| failure.diagnostic().to_owned())
            .collect::<Vec<_>>()
    });
    let noop_waker = std::task::Waker::noop();
    let mut noop_cx = TaskContext::from_waker(noop_waker);
    match close_fut.as_mut().poll(&mut noop_cx) {
        Poll::Ready(failures) => {
            record.pending_effect_terminal = Some(ChildStart::EffectsClosed { failures });
        }
        Poll::Pending => {
            detach_completion(async move {
                let failures = close_fut.await;
                let _ = events.send(ChildStart::EffectsClosed { failures });
            });
        }
    }
    true
}

#[op2(fast)]
pub(super) fn op_context_child_effect_count(
    state: &mut OpState,
    #[bigint] child: u64,
) -> Result<u32, deno_error::JsErrorBox> {
    let count = state
        .borrow::<DomainState>()
        .effect_callbacks_by_owner
        .get(&GuestResourceOwner::Foreign(child))
        .map_or(0, BTreeSet::len);
    u32::try_from(count)
        .map_err(|_| deno_error::JsErrorBox::generic("child Effect count exceeds u32"))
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

    match receiver.recv_async().await {
        Some(ChildStart::EffectClaim {
            token,
            dispatch_batch,
            outcome,
        }) => {
            let expected = dispatch_batch.wait_all_dispatched_async().await;
            let mut claims = Vec::with_capacity(expected);
            claims.push((token, outcome));
            let mut trailing = None;
            while claims.len() < expected {
                match receiver.recv_async().await {
                    Some(ChildStart::EffectClaim { token, outcome, .. }) => {
                        claims.push((token, outcome));
                    }
                    Some(other) => {
                        trailing = Some(other);
                        break;
                    }
                    None => break,
                }
            }
            let tokens = claims.iter().map(|(token, _)| *token).collect();
            let mut state = state.borrow_mut();
            let domain = state.borrow_mut::<DomainState>();
            if let Some(trailing_event) = trailing
                && let Some(record) = domain.child_records.get_mut(&child)
            {
                record.pending_effect_terminal = Some(trailing_event);
            }
            for (token, reply) in claims {
                domain.insert_child_effect_reply(token, child, reply);
            }
            ChildEffectStep {
                done: false,
                tokens,
                failures: Vec::new(),
                error: None,
            }
        }
        Some(ChildStart::EffectsClosed { failures }) => ChildEffectStep {
            done: true,
            tokens: Vec::new(),
            failures,
            error: None,
        },
        Some(ChildStart::Failed(error)) => ChildEffectStep {
            done: true,
            tokens: Vec::new(),
            failures: Vec::new(),
            error: Some(error),
        },
        Some(ChildStart::Activated { .. }) => ChildEffectStep {
            done: true,
            tokens: Vec::new(),
            failures: Vec::new(),
            error: Some("unexpected child activation while draining Effects".into()),
        },
        None => ChildEffectStep {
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
        let Some((owner, reply)) = state.remove_child_effect_reply(token) else {
            return false;
        };
        if owner != child {
            state.insert_child_effect_reply(token, owner, reply);
            return false;
        }
        let result = if outcome.failed {
            Err(ChildApplyError(outcome.diagnostic))
        } else {
            Ok(())
        };
        let _ = reply.send(result);
    }
    state.maybe_retire_child_external_effect_bridge();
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
            Arc::clone(&record.activation),
            Arc::clone(&record.executor.activation),
            Arc::clone(&record.executor.activated),
            target_identity,
        )
    };
    activated.store(false, Ordering::Release);

    let completion_handle = handle.clone();
    let result_slot = ChildResultSlot::new();
    let result_guard = ChildResultSlotGuard::new(Arc::clone(&result_slot), Arc::clone(&activation));
    let failure_sender = Arc::clone(&activation_sender);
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
            let error = match &result {
                Ok(_) => "child lifecycle operation settled without activating a generation".into(),
                Err(error) => error.clone(),
            };
            let _ = failure_sender.send(ChildStart::Failed(error));
        }
        result_guard.complete(result);
    });

    let (context, effects, outcome) = match activation.recv_blocking() {
        Some(ChildStart::Activated {
            context,
            effects,
            outcome,
        }) => (context, effects, outcome),
        Some(ChildStart::Failed(error)) => {
            return ChildOperationStartOutcome {
                started: false,
                error: Some(error),
            };
        }
        None => {
            return ChildOperationStartOutcome {
                started: false,
                error: Some("child Fiber activation failed".into()),
            };
        }
        Some(_) => {
            return ChildOperationStartOutcome {
                started: false,
                error: Some("unexpected child Effect event".into()),
            };
        }
    };
    let fiber = match context.fiber_projection() {
        Ok(fiber) => fiber,
        Err(error) => {
            let _ = outcome.send(Err(ChildApplyError(error.to_string())));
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
    if let Err(error) = state.insert_foreign_context(child, context.clone(), fiber, root_projection)
    {
        let _ = outcome.send(Err(ChildApplyError(error.to_string())));
        return ChildOperationStartOutcome {
            started: false,
            error: Some(error.to_string()),
        };
    }
    let direct_effect_bridge = Arc::new(AtomicBool::new(false));
    let external_events = state.child_external_effect_bridge();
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
    record.result = Some(result_slot);
    record.effect_close_started = false;
    record.pending_effect_terminal = None;
    record.direct_effect_bridge = direct_effect_bridge;
    if operation == 2 {
        state.rebind_single_child_registry_identity(child, registry_identity);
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
    let Some(Ok(completion)) = result.recv_async().await else {
        return false;
    };
    if completion.failed {
        return false;
    }
    let mut op_state = state.borrow_mut();
    let state = op_state.borrow_mut::<DomainState>();
    let Some(record) = state.child_records.get_mut(&child) else {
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

#[op2]
#[serde]
pub(super) fn op_context_child_dispose_claimed(state: &mut OpState) -> Option<ChildDisposeStep> {
    let queue = state
        .borrow::<DomainState>()
        .child_external_effect_queue
        .as_ref()
        .map(Arc::clone)?;
    let (owner, claims) =
        queue.claim_dispatched_batch_sync(std::time::Duration::from_millis(100))?;
    let tokens = claims.iter().map(|(token, _)| *token).collect();
    let domain = state.borrow_mut::<DomainState>();
    for (token, reply) in claims {
        domain.insert_child_effect_reply(token, owner, reply);
    }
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
    let (context, queue) = {
        let state = state.borrow();
        let domain = state.borrow::<DomainState>();
        (
            domain
                .child_records
                .get(&child)
                .map(|record| record.context.clone()),
            domain.child_external_effect_queue.as_ref().map(Arc::clone),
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
    let Some(queue) = queue else {
        context.wait_dispose().await;
        return finish_child_dispose(&state, child);
    };

    let Some((owner, claims)) = queue.claim_next_batch_or_dispose(&context).await else {
        return finish_child_dispose(&state, child);
    };

    let tokens = claims.iter().map(|(token, _)| *token).collect();
    {
        let mut op_state = state.borrow_mut();
        let domain = op_state.borrow_mut::<DomainState>();
        for (token, reply) in claims {
            domain.insert_child_effect_reply(token, owner, reply);
        }
    }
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

    let mut visited = BTreeSet::new();
    let mut frontier = VecDeque::new();
    visited.insert(child);
    frontier.push_back(child);
    while let Some(parent) = frontier.pop_front() {
        if let Some(children) = state.children_by_parent.get(&parent) {
            for &candidate in children {
                if state
                    .child_records
                    .get(&candidate)
                    .is_some_and(|record| record.context.dispose_complete())
                    && visited.insert(candidate)
                {
                    frontier.push_back(candidate);
                }
            }
        }
        if let Some(pending) = state.pending_children_by_parent.get(&parent) {
            for &candidate in pending {
                if state
                    .pending_child_records
                    .get(&candidate)
                    .is_some_and(|record| {
                        cordis_core::__internal::foreign_dispose_complete(&record.handle)
                    })
                    && visited.insert(candidate)
                {
                    frontier.push_back(candidate);
                }
            }
        }
    }
    let released_children: Vec<u64> = visited.into_iter().collect();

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
    for &released in &released_children {
        if let Some(record) = state.remove_pending_child_record(released) {
            record.activation.cancel();
            record.activation.close();
            state.fiber_projections.remove(&record.handle.id());
        }
        state.remove_child_effect_resources(released);
        if let Some(record) = state.remove_child_record(released) {
            record.activation.close();
        }
        state.retire_foreign_instance_resources(released);
    }

    let mut released_registry_identities = Vec::new();
    for registry_identity in registry_identities {
        let release_identity = !registry_has_live_child(state, registry_identity)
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
            state.remove_registry_identity(registry_identity);
            released_registry_identities.push(registry_identity);
        }
    }
    state.maybe_retire_child_external_effect_bridge();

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
