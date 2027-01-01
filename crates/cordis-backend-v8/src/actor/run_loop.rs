//! Actor command dispatch, turn completion, and retirement.

use super::*;
#[path = "run_loop/portable_calls.rs"]
mod portable_calls;
use portable_calls::PortableCalls;

struct PendingPackageActivation {
    #[cfg(feature = "node-compat")]
    evaluation: PackageActivationFuture,
    cancel: v8::Global<v8::Function>,
    #[cfg(feature = "node-compat")]
    closing: futures::future::LocalBoxFuture<'static, ()>,
    turn: u64,
    barrier: Option<V8ActorBarrier>,
    reply: oneshot::Sender<Result<(), V8ActorError>>,
}

pub(super) struct ActorBootstrap {
    pub(super) receiver: ActorCommandReceiver,
    pub(super) ready: mpsc::SyncSender<Result<v8::IsolateHandle, V8ActorError>>,
    pub(super) snapshot: Arc<Mutex<SnapshotState>>,
    pub(super) node_event_loop_wakes: Arc<AtomicU64>,
    pub(super) domain_control: Arc<Mutex<DomainControlState>>,
    pub(super) domain: V8CompatibilityDomainId,
    pub(super) portable_invocations: Arc<PortableInvocationRegistry>,
    pub(super) next_parked_callback_barrier: Arc<Mutex<Option<V8ActorBarrier>>>,
    pub(super) environment: V8EnvironmentProfile,
    pub(super) host_modules: BTreeMap<String, ModuleSpecifier>,
    pub(super) drive_event_loop_while_idle: bool,
    pub(super) module_load_observer: Option<Arc<dyn crate::v8_host::V8ModuleLoadObserver>>,
    pub(super) dsh_pty_addon: Option<crate::v8_host::DshPtyAddonSpec>,
    pub(super) sandbox: Option<crate::permissions::JsPackageSandboxConfig>,
}

pub(super) fn actor_main(bootstrap: ActorBootstrap) {
    let ActorBootstrap {
        mut receiver,
        ready,
        snapshot,
        node_event_loop_wakes,
        domain_control,
        domain,
        portable_invocations,
        next_parked_callback_barrier,
        environment,
        host_modules,
        drive_event_loop_while_idle,
        module_load_observer,
        dsh_pty_addon,
        sandbox,
    } = bootstrap;
    let runtime = match tokio_rt::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => ActorRuntime::new(runtime),
        Err(error) => {
            let _ = ready.send(Err(V8ActorError::Startup(error.to_string())));
            return;
        }
    };
    let _runtime_guard = runtime.enter();
    #[cfg(not(feature = "node-compat"))]
    let _ = (&node_event_loop_wakes, drive_event_loop_while_idle);
    #[cfg(feature = "node-compat")]
    let mut package_resolver = None;
    let mut isolate = match environment {
        V8EnvironmentProfile::Minimal => match sandbox {
            Some(cfg) => match crate::permissions::compatibility_runtime_for_package(
                cfg.package_root,
                &cfg.policy,
                cfg.lock_entry.as_ref(),
                cfg.container_dirs,
                cfg.host_env,
            ) {
                Ok((rt, _checker)) => ActorIsolate::Core(rt),
                Err(error) => {
                    let _ = ready.send(Err(V8ActorError::Startup(error.to_string())));
                    return;
                }
            },
            None => ActorIsolate::Core(compatibility_runtime()),
        },
        V8EnvironmentProfile::WebT059 => {
            #[cfg(not(feature = "node-compat"))]
            {
                let _ = (host_modules, module_load_observer, dsh_pty_addon, sandbox);
                let _ = ready.send(Err(V8ActorError::Startup(
                    "V8EnvironmentProfile::WebT059 requires feature `node-compat`".to_owned(),
                )));
                return;
            }
            #[cfg(feature = "node-compat")]
            {
                if sandbox.is_some() {
                    let _ = ready.send(Err(V8ActorError::Startup(
                        "sandbox confinement is not yet supported for V8EnvironmentProfile::WebT059"
                            .to_owned(),
                    )));
                    return;
                }
                let (mut worker, resolver) =
                    match crate::v8_host::compatibility_node_worker_with_observer(
                        host_modules,
                        module_load_observer,
                    ) {
                        Ok(pair) => pair,
                        Err(error) => {
                            let _ = ready.send(Err(V8ActorError::Startup(format!("{error:#}"))));
                            return;
                        }
                    };
                package_resolver = Some(resolver);
                if let Some(addon) = dsh_pty_addon {
                    worker.js_runtime.op_state().borrow_mut().put(addon);
                }
                if let Err(error) = runtime.block_on(crate::v8_host::install_node_environment(
                    &mut worker.js_runtime,
                )) {
                    let _ = ready.send(Err(V8ActorError::Startup(format!("{error:#}"))));
                    return;
                }
                ActorIsolate::Node(worker)
            }
        }
    };
    #[cfg(feature = "node-compat")]
    crate::v8_host::install_node_package_resolver(&mut isolate, package_resolver.clone());
    let portable_event_actor_callback_active = Arc::new(AtomicBool::new(false));
    {
        let state = isolate.op_state();
        let mut state = state.borrow_mut();
        let domain_state = state.borrow_mut::<crate::v8_host::DomainState>();
        domain_state.portable_invocations = Some(Arc::clone(&portable_invocations));
        domain_state.portable_event_actor_callback_active =
            Some(Arc::clone(&portable_event_actor_callback_active));
    }
    let isolate_handle = isolate.v8_isolate().thread_safe_handle();
    {
        let mut snapshot = snapshot.lock();
        snapshot.live_domains = 1;
        snapshot.live_domain_leases = 1;
        snapshot.owner_lease_live = true;
        push_event(&mut snapshot, V8ActorPhase::DomainStarted, None, None);
    }
    if ready.send(Ok(isolate_handle)).is_err() {
        snapshot.lock().live_domains = 0;
        return;
    }
    let mut instances = BTreeMap::new();
    let mut prepared_configs = BTreeMap::<u64, bool>::new();
    let mut owner_lease_live = true;
    let mut terminal_reply = None;
    let mut pending_commands = VecDeque::new();
    let mut next_generation_correlation = 0_u64;
    let mut package_activations = BTreeMap::<u64, PendingPackageActivation>::new();

    'actor: loop {
        let command = match pending_commands.pop_front() {
            Some(command) => command,
            #[cfg(feature = "node-compat")]
            None if package_resolver.is_some() && !instances.is_empty() => {
                enum IdleWork {
                    Command(Option<Box<ActorCommand>>),
                    ChildEffect(crate::v8_host::ChildExternalClaim),
                    PackageActivation(u64, Result<(), V8ActorError>),
                }
                match runtime.block_on(std::future::poll_fn(|cx| {
                    let (interrupted, shutting_down) = {
                        let control = domain_control.lock();
                        let interrupted = control.interrupted();
                        if interrupted
                            && let Some(instance) = control
                                .parked
                                .iter()
                                .find(|frame| frame.interrupt_ack.is_some())
                                .map(|frame| frame.instance)
                                .filter(|instance| package_activations.contains_key(instance))
                                .or_else(|| package_activations.keys().next().copied())
                        {
                            return Poll::Ready(Ok(IdleWork::PackageActivation(
                                instance,
                                Err(V8ActorError::Interrupted { phase: "activate" }),
                            )));
                        }
                        (interrupted, control.admission == DomainAdmission::Shutdown)
                    };
                    for (&instance, pending) in &mut package_activations {
                        if shutting_down
                            || pending.reply.poll_closed(cx).is_ready()
                            || pending.closing.as_mut().poll(cx).is_ready()
                        {
                            return Poll::Ready(Ok(IdleWork::PackageActivation(
                                instance,
                                Err(V8ActorError::StaleGeneration),
                            )));
                        }
                    }
                    if (drive_event_loop_while_idle || !package_activations.is_empty())
                        && !interrupted
                    {
                        {
                            let mut control = domain_control.lock();
                            if control.foreground_aborted
                                || matches!(control.admission, DomainAdmission::Interrupt(_))
                            {
                                cx.waker().wake_by_ref();
                                return Poll::Pending;
                            }
                            control.polling_package_events = !package_activations.is_empty();
                        }
                        node_event_loop_wakes.fetch_add(1, Ordering::Relaxed);
                        let events = isolate.poll_event_loop(cx, Default::default());
                        let mut control = domain_control.lock();
                        control.polling_package_events = false;
                        if control.foreground_aborted
                            || matches!(control.admission, DomainAdmission::Interrupt(_))
                        {
                            cx.waker().wake_by_ref();
                            return Poll::Pending;
                        }
                        if let Poll::Ready(Err(error)) = events {
                            return Poll::Ready(Err(error.to_string()));
                        }
                    }
                    for (&instance, pending) in &mut package_activations {
                        if let Poll::Ready(result) = pending.evaluation.as_mut().poll(cx) {
                            return Poll::Ready(Ok(IdleWork::PackageActivation(
                                instance,
                                result.map(|_| ()).map_err(|error| V8ActorError::Guest {
                                    phase: "activate",
                                    diagnostic: error.to_string(),
                                }),
                            )));
                        }
                    }
                    if let Poll::Ready(command) = receiver.poll_recv(cx) {
                        return Poll::Ready(Ok(IdleWork::Command(command.map(Box::new))));
                    }
                    let queue = {
                        let state = isolate.op_state();
                        let state = state.borrow();
                        state
                            .borrow::<crate::v8_host::DomainState>()
                            .child_external_effect_queue
                            .clone()
                    };
                    if let Some(queue) = queue
                        && let Poll::Ready(claim) = queue.poll_pop_front(cx)
                    {
                        return Poll::Ready(Ok(IdleWork::ChildEffect(claim)));
                    }
                    Poll::Pending
                })) {
                    Ok(IdleWork::Command(Some(command))) => *command,
                    Ok(IdleWork::Command(None)) => break,
                    Ok(IdleWork::PackageActivation(instance, settlement)) => {
                        let pending = package_activations.remove(&instance).unwrap();
                        finish_pending_package_activation(
                            &mut isolate,
                            &domain_control,
                            &snapshot,
                            instance,
                            &instances[&instance],
                            pending,
                            settlement,
                        );
                        continue;
                    }
                    Ok(IdleWork::ChildEffect(first)) => {
                        runtime.block_on(run_idle_child_effects(
                            &mut isolate,
                            &domain_control,
                            first,
                        ));
                        let trace = take_recorded_trace(&mut isolate);
                        let mut state = snapshot.lock();
                        refresh_actor_domain_snapshot(&mut isolate, &mut state);
                        if let Some(trace) = trace {
                            state.last_trace = Some(trace);
                        }
                        continue;
                    }
                    Err(error) => {
                        let mut snapshot = snapshot.lock();
                        snapshot.terminal_cleanup_error = Some(error.to_string());
                        snapshot.terminal = V8ActorTerminal::Crashed;
                        push_event(
                            &mut snapshot,
                            V8ActorPhase::DomainCrashed,
                            None,
                            Some(error.to_string()),
                        );
                        break;
                    }
                }
            }
            None => match runtime.block_on(receiver.recv()) {
                Some(command) => command,
                None => break,
            },
        };
        match command {
            ActorCommand::InterruptTurn | ActorCommand::WakePackageRetirement => {}
            ActorCommand::RetireCapabilityProvider => {
                isolate
                    .op_state()
                    .borrow_mut()
                    .borrow_mut::<crate::v8_host::DomainState>()
                    .drain_retired_capability_providers();
                let mut snap = snapshot.lock();
                refresh_actor_domain_snapshot(&mut isolate, &mut snap);
            }
            #[cfg(test)]
            ActorCommand::CrashForTest { barrier } => {
                barrier.block_actor();
                panic!("deterministic actor crash probe")
            }
            ActorCommand::CallServiceJson {
                instance,
                fiber,
                service,
                method,
                args,
                reply,
            } => {
                if !crate::v8_host::matches_service_route(&mut isolate, instance, &fiber) {
                    let _ = reply.send(Err(V8ActorError::StaleGeneration));
                    continue;
                }
                let Some(turn) = domain_control.lock().begin_turn(instance) else {
                    let _ = reply.send(Err(V8ActorError::Unavailable));
                    continue;
                };
                let result = runtime
                    .block_on(evaluate_service_json(
                        &mut isolate,
                        instance,
                        turn,
                        &service,
                        &method,
                        &args,
                    ))
                    .map_err(|error| V8ActorError::Guest {
                        phase: "service-call",
                        diagnostic: format!("{error:#}"),
                    });
                let interrupted = complete_actor_turn(&domain_control, &mut isolate, turn);
                let _ = reply.send(if interrupted {
                    Err(V8ActorError::Interrupted {
                        phase: "service-call",
                    })
                } else {
                    result
                });
            }
            ActorCommand::PreparePackage { package, reply } => {
                let result = if !owner_lease_live {
                    Err(V8ActorError::StaleDomainLease)
                } else if domain_control.lock().admission != DomainAdmission::Open {
                    Err(V8ActorError::Unavailable)
                } else {
                    runtime
                        .block_on(evaluate_package_component_metadata(
                            &mut isolate,
                            &package,
                            #[cfg(feature = "node-compat")]
                            package_resolver.as_ref(),
                        ))
                        .map_err(|error| V8ActorError::Guest {
                            phase: "package-preparation",
                            diagnostic: format!("{error:#}"),
                        })
                };
                let _ = reply.send(result);
            }
            ActorCommand::PrepareConfig {
                prepared,
                config,
                reply,
            } => {
                if !owner_lease_live {
                    let _ = reply.send(Err(V8ActorError::StaleDomainLease));
                    continue;
                }
                if domain_control.lock().admission != DomainAdmission::Open {
                    let _ = reply.send(Err(V8ActorError::Unavailable));
                    continue;
                }
                {
                    let mut snapshot = snapshot.lock();
                    push_event(
                        &mut snapshot,
                        V8ActorPhase::ConfigPreparationStarted,
                        None,
                        None,
                    );
                }
                let result = runtime
                    .block_on(evaluate_config_preparation(
                        &mut isolate,
                        prepared,
                        0,
                        &config,
                    ))
                    .map_err(|error| V8ActorError::Guest {
                        phase: "prepare",
                        diagnostic: format!("{error:#}"),
                    });
                snapshot.lock().host_facade_evaluations = host_facade_evaluations(&mut isolate);
                match &result {
                    Ok(()) => {
                        prepared_configs.insert(prepared, false);
                        let mut snapshot = snapshot.lock();
                        snapshot.live_prepared_configs = prepared_configs.len();
                        push_event(
                            &mut snapshot,
                            V8ActorPhase::ConfigPreparationCompleted,
                            None,
                            None,
                        );
                    }
                    Err(error) => {
                        let mut snapshot = snapshot.lock();
                        if let Some(trace) = take_recorded_trace(&mut isolate) {
                            snapshot.last_trace = Some(trace.clone());
                            snapshot.completed_traces.push(trace);
                        }
                        push_event(
                            &mut snapshot,
                            V8ActorPhase::TaskFailed,
                            None,
                            Some(error.to_string()),
                        );
                    }
                }
                let _ = reply.send(result);
            }
            ActorCommand::ReleasePreparedConfig { prepared } => {
                prepared_configs.remove(&prepared);
                remove_prepared_config(&mut isolate, prepared);
                snapshot.lock().live_prepared_configs = prepared_configs.len();
            }
            ActorCommand::Instantiate {
                instance,
                definition,
                barrier,
                reply,
            } => {
                if !owner_lease_live {
                    let _ = reply.send(Err(V8ActorError::StaleDomainLease));
                    continue;
                }
                if domain_control.lock().admission != DomainAdmission::Open {
                    let _ = reply.send(Err(V8ActorError::Unavailable));
                    continue;
                }
                if reply.is_closed() {
                    continue;
                }
                if let Some(prepared) = definition.prepared_config_id() {
                    let Some(used) = prepared_configs.get_mut(&prepared) else {
                        let _ = reply.send(Err(V8ActorError::Unavailable));
                        continue;
                    };
                    if *used {
                        remove_prepared_config(&mut isolate, prepared);
                        let result = runtime
                            .block_on(evaluate_config_preparation(
                                &mut isolate,
                                prepared,
                                instance,
                                &definition.config,
                            ))
                            .map_err(|error| V8ActorError::Guest {
                                phase: "instantiate",
                                diagnostic: format!("{error:#}"),
                            });
                        if let Err(error) = result {
                            let _ = reply.send(Err(error));
                            continue;
                        }
                    } else {
                        *used = true;
                    }
                }
                instances.insert(instance, definition);
                {
                    let mut snapshot = snapshot.lock();
                    snapshot.live_instances = instances.len();
                    snapshot.live_domain_leases = instances.len() + usize::from(owner_lease_live);
                    push_event(
                        &mut snapshot,
                        V8ActorPhase::InstanceAllocated,
                        Some(instance),
                        None,
                    );
                }
                if let Some(barrier) = &barrier {
                    barrier.block_actor();
                }
                if reply.send(Ok(())).is_err() {
                    instances.remove(&instance);
                    let mut snapshot = snapshot.lock();
                    snapshot.live_instances = instances.len();
                    snapshot.live_domain_leases = instances.len() + usize::from(owner_lease_live);
                    push_event(
                        &mut snapshot,
                        V8ActorPhase::AllocationCancelled,
                        Some(instance),
                        None,
                    );
                }
                if let Some(barrier) = &barrier {
                    barrier.mark_cleaned();
                }
            }
            ActorCommand::Activate {
                instance,
                context,
                generation,
                fiber,
                effects,
                commands,
                next_effect_barrier,
                barrier,
                mut reply,
            } => {
                let Some(definition) = instances.get(&instance) else {
                    let _ = reply.send(Err(V8ActorError::Unavailable));
                    continue;
                };
                let turn = {
                    let mut control = domain_control.lock();
                    control.begin_turn(instance)
                };
                let Some(turn) = turn else {
                    let _ = reply.send(Err(V8ActorError::Unavailable));
                    continue;
                };
                if let Some(barrier) = &barrier {
                    barrier.block_actor();
                }
                {
                    let mut snapshot = snapshot.lock();
                    push_event(
                        &mut snapshot,
                        V8ActorPhase::ActivationStarted,
                        Some(instance),
                        None,
                    );
                }
                if matches!(&definition.config.workload, V8Workload::ActorCrash) {
                    instances.clear();
                    let mut snapshot = snapshot.lock();
                    snapshot.live_instances = 0;
                    snapshot.live_domain_leases = 0;
                    snapshot.owner_lease_live = false;
                    snapshot.terminal = V8ActorTerminal::Crashed;
                    push_event(
                        &mut snapshot,
                        V8ActorPhase::DomainCrashed,
                        Some(instance),
                        Some("injected actor-fatal boundary".into()),
                    );
                    drop(snapshot);
                    complete_actor_turn(&domain_control, &mut isolate, turn);
                    let _ = reply.send(Err(V8ActorError::Crashed { phase: "activate" }));
                    if let Some(barrier) = &barrier {
                        barrier.mark_cleaned();
                    }
                    break 'actor;
                }
                if matches!(
                    &definition.config.workload,
                    V8Workload::LoaderCatalogProvider { .. }
                        | V8Workload::CmdlineProvider(_)
                        | V8Workload::PackageModulePlugin(_)
                        | V8Workload::FunctionPlugin { .. }
                        | V8Workload::ComponentPlugin { .. }
                        | V8Workload::ContextProxyPlugin { .. }
                        | V8Workload::ConfigStandardSchema { .. }
                        | V8Workload::ChildRegistry { .. }
                        | V8Workload::ChildUpdateReplace
                        | V8Workload::ChildSelfDispose
                        | V8Workload::ChildLifecycleCleanup
                        | V8Workload::PromiseEffects(_)
                        | V8Workload::IteratorEffects(_)
                        | V8Workload::ErrorShapes
                        | V8Workload::ServiceReentry { .. }
                        | V8Workload::ServiceObjectIdentity { .. }
                        | V8Workload::ServiceValueShapes { .. }
                        | V8Workload::ServiceWithdrawalReplacement { .. }
                        | V8Workload::PortableServiceConsumer { .. }
                        | V8Workload::PortableServiceProvider { .. }
                        | V8Workload::PortableCapability
                        | V8Workload::PortableCapabilityRetained
                        | V8Workload::PortableCapabilityCallProvider
                        | V8Workload::PortableCapabilityMatrixProvider
                        | V8Workload::PortableCapabilityCallSource
                        | V8Workload::PortableCapabilityMatrixSource { .. }
                        | V8Workload::PortableCapabilityMatrixStreamController
                        | V8Workload::PortableCapabilityMatrixStreamBootstrap { .. }
                        | V8Workload::PortableCapabilityCallConsumer { .. }
                        | V8Workload::PortableEventQueryConsumer { .. }
                        | V8Workload::PortableEventWaterfallConsumer { .. }
                        | V8Workload::PortableEventListener { .. }
                        | V8Workload::MixinConfiguredInject { .. }
                ) && let Err(error) =
                    install_foreign_context(&mut isolate, instance, context, fiber.clone())
                {
                    complete_actor_turn(&domain_control, &mut isolate, turn);
                    let err = V8ActorError::Guest {
                        phase: "activate",
                        diagnostic: format!("{error:#}"),
                    };
                    record_activation_result(
                        &mut isolate,
                        &snapshot,
                        instance,
                        Some(&Err(err.clone())),
                    );
                    let _ = reply.send(Err(err));
                    if let Some(barrier) = &barrier {
                        barrier.mark_cleaned();
                    }
                    continue;
                }
                next_generation_correlation = next_generation_correlation.wrapping_add(1);
                install_host_diagnostic_correlation(
                    &mut isolate,
                    HostDiagnosticCorrelation::new(
                        domain.clone(),
                        instance,
                        next_generation_correlation,
                        fiber.fiber_id().clone(),
                    ),
                );
                install_effect_generation(
                    &mut isolate,
                    instance,
                    generation,
                    effects,
                    commands,
                    next_effect_barrier,
                );
                let release_fixture_contexts = matches!(
                    &definition.config.workload,
                    V8Workload::EventModes
                        | V8Workload::Bail
                        | V8Workload::Waterfall
                        | V8Workload::WaterfallFailure
                        | V8Workload::ListenerRouting
                        | V8Workload::ListenerRoutingFailure
                        | V8Workload::NestedMutation
                        | V8Workload::NestedMutationFailure
                        | V8Workload::AroundNext
                        | V8Workload::AroundNextDoubleFailure
                        | V8Workload::AroundNextStaleFailure
                        | V8Workload::EventErrors
                        | V8Workload::EventErrorsFailure
                        | V8Workload::ErrorShapes
                );
                #[cfg(feature = "test-support")]
                let release_fixture_contexts = release_fixture_contexts
                    || matches!(
                        definition.config.workload,
                        V8Workload::ListenerRoutingSendFailure
                    );
                {
                    let state = isolate.op_state();
                    state
                        .borrow_mut()
                        .borrow_mut::<crate::v8_host::DomainState>()
                        .active_instance = Some(instance);
                }
                #[cfg(feature = "node-compat")]
                let mut suspension = None;
                #[cfg(feature = "node-compat")]
                let result = if let V8Workload::PackageModulePlugin(package) =
                    &definition.config.workload
                    && package_resolver.is_some()
                {
                    match runtime.block_on(start_package_activation(
                        &mut isolate,
                        instance,
                        package,
                        package_resolver.as_ref(),
                    )) {
                        Ok(activation) => {
                            suspension = Some(activation);
                            None
                        }
                        Err(error) => Some(Err(V8ActorError::Guest {
                            phase: "activate",
                            diagnostic: format!("{error:#}"),
                        })),
                    }
                } else {
                    activate_instance(
                        &runtime,
                        &mut isolate,
                        instance,
                        definition,
                        &mut reply,
                        package_resolver.as_ref(),
                    )
                };
                #[cfg(not(feature = "node-compat"))]
                let result = activate_instance(
                        &runtime,
                        &mut isolate,
                        instance,
                        definition,
                        &mut reply,
                    );
                remove_host_diagnostic_correlation(&mut isolate);
                let diagnostics = take_host_diagnostics(&mut isolate);
                snapshot.lock().host_diagnostics.extend(diagnostics);
                {
                    let state = isolate.op_state();
                    let mut state = state.borrow_mut();
                    let domain = state.borrow_mut::<crate::v8_host::DomainState>();
                    domain.active_instance = None;
                    if release_fixture_contexts {
                        domain.release_instance_runtimes(instance);
                    }
                }
                snapshot.lock().host_facade_evaluations = host_facade_evaluations(&mut isolate);
                #[cfg(feature = "node-compat")]
                if let Some((evaluation, cancel)) = suspension {
                    let context = {
                        let mut control = domain_control.lock();
                        let context = control.active.as_ref().unwrap().context.clone();
                        assert!(control.park_turn(turn));
                        context
                    };
                    package_activations.insert(
                        instance,
                        PendingPackageActivation {
                            evaluation,
                            cancel,
                            closing: Box::pin(
                                async move { context.wait_generation_closing().await },
                            ),
                            turn,
                            barrier,
                            reply,
                        },
                    );
                    continue;
                }
                if complete_actor_turn(&domain_control, &mut isolate, turn) {
                    let mut snapshot = snapshot.lock();
                    push_event(
                        &mut snapshot,
                        V8ActorPhase::DomainInterrupted,
                        Some(instance),
                        Some("hard V8 interrupt".into()),
                    );
                    drop(snapshot);
                    let _ = reply.send(Err(V8ActorError::Interrupted { phase: "activate" }));
                    if let Some(barrier) = &barrier {
                        barrier.mark_cleaned();
                    }
                    continue;
                }
                record_activation_result(&mut isolate, &snapshot, instance, result.as_ref());
                if let Some(result) = result {
                    let _ = reply.send(result.map(|_| ()));
                }
                if let Some(barrier) = &barrier {
                    barrier.mark_cleaned();
                }
            }
            command @ (ActorCommand::InvokePortable { .. }
            | ActorCommand::InvokePortableCapabilities { .. }
            | ActorCommand::InvokePortableEventQuery { .. }
            | ActorCommand::InvokePortableEventAround { .. }) => {
                PortableCalls {
                    runtime: &runtime,
                    isolate: &mut isolate,
                    receiver: &mut receiver,
                    pending_commands: &mut pending_commands,
                    instances: &mut instances,
                    snapshot: &snapshot,
                    domain_control: &domain_control,
                    portable_invocations: &portable_invocations,
                    next_parked_callback_barrier: &next_parked_callback_barrier,
                    portable_event_actor_callback_active: &portable_event_actor_callback_active,
                    owner_lease_live,
                }
                .dispatch(command);
            }
            ActorCommand::ResolvedPortableEventFailureReceipt { receipt, reply } => {
                let identity = {
                    let state = isolate.op_state();
                    let state = state.borrow();
                    state
                        .borrow::<crate::v8_host::DomainState>()
                        .last_consumed_event_failure_receipt
                        .as_ref()
                        .filter(|(candidate, _)| *candidate == receipt)
                        .map(|(_, identity)| identity.clone())
                };
                let _ = reply.send(identity);
            }
            ActorCommand::ForegroundEffects {
                mount,
                loader,
                reply,
            } => {
                let state = isolate.op_state();
                let state = state.borrow();
                let domain = state.borrow::<crate::v8_host::DomainState>();
                let mut groups = domain
                    .effect_generations
                    .iter()
                    .rev()
                    .map(|(&instance, generation)| {
                        let fiber = domain
                            .foreign_contexts
                            .get(&instance)
                            .map(|record| record.fiber.fiber_id());
                        let priority = if fiber.is_some() && fiber == loader.as_ref() {
                            2
                        } else if fiber.is_some() && fiber == mount.as_ref() {
                            1
                        } else {
                            0
                        };
                        (priority, instance, generation.group.clone())
                    })
                    .collect::<Vec<_>>();
                groups.sort_by_key(|(priority, _, _)| *priority);
                let _ = reply.send(
                    groups
                        .into_iter()
                        .map(|(_, instance, group)| (instance, group))
                        .collect(),
                );
            }
            ActorCommand::PortableEventRegistrations { reply } => {
                let registrations = {
                    let state = isolate.op_state();
                    let state = state.borrow();
                    state
                        .borrow::<crate::v8_host::DomainState>()
                        .portable_event_callbacks
                        .values()
                        .filter_map(|callback| callback.registration.clone())
                        .collect()
                };
                let _ = reply.send(registrations);
            }
            ActorCommand::Close { instance, reply } => {
                if let Some(pending) = package_activations.remove(&instance) {
                    finish_pending_package_activation(
                        &mut isolate,
                        &domain_control,
                        &snapshot,
                        instance,
                        &instances[&instance],
                        pending,
                        Err(V8ActorError::StaleGeneration),
                    );
                }
                let (guest_available, turn) = {
                    let mut control = domain_control.lock();
                    let context = control.generations.get(&instance).cloned();
                    (
                        !control.interrupted(),
                        context.and_then(|context| control.begin_cleanup_turn(instance, context)),
                    )
                };
                let result = close_actor_instance(
                    &runtime,
                    &mut isolate,
                    &mut instances,
                    &snapshot,
                    owner_lease_live,
                    instance,
                    guest_available,
                );
                if let Some(turn) = turn {
                    complete_actor_turn(&domain_control, &mut isolate, turn);
                }
                if !owner_lease_live && instances.is_empty() {
                    terminal_reply = Some((reply, result));
                    break;
                }
                let _ = reply.send(result);
            }
            ActorCommand::RunEffect {
                instance,
                token,
                dispatch_batch,
                barrier,
                reply,
            } => {
                let expected = dispatch_batch.wait_all_dispatched();
                let mut batch = Vec::with_capacity(expected);
                batch.push((instance, token, barrier, reply));
                if batch.len() < expected && !pending_commands.is_empty() {
                    let mut retained = VecDeque::with_capacity(pending_commands.len());
                    while let Some(cmd) = pending_commands.pop_front() {
                        match cmd {
                            ActorCommand::RunEffect {
                                instance: inst,
                                token: tok,
                                dispatch_batch: candidate,
                                barrier: bar,
                                reply: rep,
                            } if batch.len() < expected
                                && Arc::ptr_eq(&dispatch_batch, &candidate) =>
                            {
                                batch.push((inst, tok, bar, rep));
                            }
                            other => retained.push_back(other),
                        }
                    }
                    pending_commands = retained;
                }
                while batch.len() < expected {
                    let Some(command) = runtime.block_on(receiver.recv()) else {
                        break 'actor;
                    };
                    match command {
                        ActorCommand::RunEffect {
                            instance,
                            token,
                            dispatch_batch: candidate,
                            barrier,
                            reply,
                        } if Arc::ptr_eq(&dispatch_batch, &candidate) => {
                            batch.push((instance, token, barrier, reply));
                        }
                        command => pending_commands.push_back(command),
                    }
                }
                let turn = {
                    let mut control = domain_control.lock();
                    let context = control.generations.get(&instance).cloned();
                    context.and_then(|context| control.begin_cleanup_turn(instance, context))
                };
                let Some(turn) = turn else {
                    for (_, _, barrier, reply) in batch {
                        let _ = reply.send(Err(V8ActorError::Unavailable));
                        if let Some(barrier) = &barrier {
                            barrier.mark_cleaned();
                        }
                    }
                    continue;
                };
                for (_, _, barrier, _) in &batch {
                    if let Some(barrier) = barrier {
                        barrier.block_actor();
                    }
                }
                let tokens = batch
                    .iter()
                    .map(|(_, token, _, _)| *token)
                    .collect::<Vec<_>>();
                let fixture = match instances
                    .get(&instance)
                    .map(|definition| &definition.config.workload)
                {
                    Some(V8Workload::IteratorEffects(_)) => Some("iterator-effects.mjs"),
                    Some(V8Workload::PromiseEffects(_)) => Some("promise-effects.mjs"),
                    _ => None,
                };
                let outcomes = runtime
                    .block_on(evaluate_effect_cleanup(
                        &mut isolate,
                        instance,
                        &tokens,
                        fixture,
                    ))
                    .and_then(|()| {
                        take_effect_outcomes(&mut isolate)
                            .context("Promise Effect cleanup did not publish outcomes")
                    });
                let interrupted = complete_actor_turn(&domain_control, &mut isolate, turn);
                if let Some(trace) = take_recorded_trace(&mut isolate) {
                    snapshot.lock().last_trace = Some(trace);
                }
                {
                    let mut state = snapshot.lock();
                    refresh_actor_domain_snapshot(&mut isolate, &mut state);
                }
                for (index, (_, _, barrier, reply)) in batch.into_iter().enumerate() {
                    let result = if interrupted {
                        Err(V8ActorError::Interrupted { phase: "cleanup" })
                    } else {
                        match &outcomes {
                            Ok(outcomes) if outcomes.len() == tokens.len() => {
                                let outcome = &outcomes[index];
                                if outcome.failed {
                                    Err(V8ActorError::Guest {
                                        phase: "cleanup",
                                        diagnostic: outcome.diagnostic.clone(),
                                    })
                                } else {
                                    Ok(())
                                }
                            }
                            Ok(outcomes) => Err(V8ActorError::Guest {
                                phase: "cleanup",
                                diagnostic: format!(
                                    "cleanup returned {} outcomes for {} callbacks",
                                    outcomes.len(),
                                    tokens.len()
                                ),
                            }),
                            Err(error) => Err(V8ActorError::Guest {
                                phase: "cleanup",
                                diagnostic: format!("{error:#}"),
                            }),
                        }
                    };
                    if let Err(V8ActorError::Guest { diagnostic, .. }) = &result
                        && matches!(
                            instances
                                .get(&instance)
                                .map(|definition| &definition.config.workload),
                            Some(V8Workload::PackageModulePlugin(_))
                        )
                    {
                        isolate
                            .op_state()
                            .borrow_mut()
                            .borrow_mut::<crate::v8_host::DomainState>()
                            .package_cleanup_errors
                            .entry(instance)
                            .or_insert_with(|| diagnostic.clone());
                    }
                    let _ = reply.send(result);
                    if let Some(barrier) = &barrier {
                        barrier.mark_cleaned();
                    }
                }
            }
            #[cfg(feature = "test-support")]
            ActorCommand::ObserveRuntimeResources { reply } => {
                let _ = reply.send(crate::v8_host::observe_verifier_resources(&mut isolate));
            }
            ActorCommand::ReleaseOwnerLease { reply } => {
                if !owner_lease_live {
                    let _ = reply.send(Err(V8ActorError::StaleDomainLease));
                    continue;
                }
                owner_lease_live = false;
                let mut snapshot = snapshot.lock();
                snapshot.owner_lease_live = false;
                snapshot.live_domain_leases = instances.len();
                push_event(&mut snapshot, V8ActorPhase::DomainOwnerReleased, None, None);
                drop(snapshot);
                if instances.is_empty() {
                    terminal_reply = Some((reply, Ok(())));
                    break;
                }
                let _ = reply.send(Ok(()));
            }
            ActorCommand::Shutdown { reply } => {
                instances.clear();
                let mut snapshot = snapshot.lock();
                snapshot.live_instances = 0;
                snapshot.live_domain_leases = 0;
                snapshot.owner_lease_live = false;
                drop(snapshot);
                terminal_reply = Some((reply, Ok(())));
                break;
            }
        }
    }

    for (_, pending) in package_activations {
        let _ = pending.reply.send(Err(V8ActorError::Unavailable));
        if let Some(barrier) = pending.barrier {
            barrier.mark_cleaned();
        }
    }
    drop(pending_commands);
    drop(receiver);
    portable_invocations.fail_all(
        "portable/js-provider-unavailable",
        "V8 provider actor retired before invocation",
    );
    let guest_available = !domain_control.lock().interrupted();
    if let Some(retire) = crate::v8_host::retire_terminal_domain_projections(&mut isolate)
        && guest_available
        && let Err(error) = runtime.block_on(isolate.call(&retire))
    {
        snapshot.lock().terminal_cleanup_error =
            Some(format!("retire terminal JS projections: {error:#}"));
    }
    if let Err(error) = runtime.block_on(crate::v8_host::retire_environment(
        &mut isolate,
        guest_available,
    )) {
        let mut snapshot = snapshot.lock();
        let diagnostic = format!("retire Node environment: {error:#}");
        if let Some(previous) = &mut snapshot.terminal_cleanup_error {
            previous.push_str(&format!("; {diagnostic}"));
        } else {
            snapshot.terminal_cleanup_error = Some(diagnostic);
        }
    }
    snapshot.lock().terminal_domain_ledger =
        crate::v8_host::observe_domain_ledger(&mut isolate, guest_available);
    drop(isolate);
    let foreground_aborted = domain_control.lock().foreground_aborted;
    {
        let mut snapshot = snapshot.lock();
        snapshot.live_domains = 0;
        snapshot.live_instances = 0;
        snapshot.live_domain_leases = 0;
        snapshot.owner_lease_live = false;
        snapshot.live_context_handles = 0;
        snapshot.live_explicit_runtimes = 0;
        snapshot.live_function_effects = 0;
        snapshot.live_foreign_contexts = 0;
        snapshot.live_service_values = 0;
        snapshot.live_portable_providers = 0;
        snapshot.live_portable_invocations = 0;
        snapshot.live_mixin_registrations = 0;
        snapshot.live_child_fibers = 0;
        snapshot.retained_child_records = 0;
        snapshot.retained_registry_identities = 0;
        snapshot.js_registry_runtime_projections = 0;
        snapshot.js_child_fiber_projections = 0;
        snapshot.live_effect_callbacks = 0;
        snapshot.live_effect_children = 0;
        snapshot.live_effect_tokens = 0;
        snapshot.live_dispatch_sessions = 0;
        snapshot.live_event_callbacks = 0;
        snapshot.live_event_registrations = 0;
        snapshot.live_next_tokens = 0;
        snapshot.live_portable_event_waterfalls = 0;
        snapshot.live_prepared_configs = 0;
        snapshot.live_capability_owned = 0;
        snapshot.live_capability_refs = 0;
        snapshot.live_capability_senders = 0;
        snapshot.live_capability_receivers = 0;
        if snapshot.terminal == V8ActorTerminal::Running {
            let (terminal, phase) = if foreground_aborted {
                (
                    V8ActorTerminal::Interrupted,
                    V8ActorPhase::DomainInterrupted,
                )
            } else {
                (V8ActorTerminal::Closed, V8ActorPhase::DomainClosed)
            };
            snapshot.terminal = terminal;
            push_event(&mut snapshot, phase, None, None);
        }
    }
    if let Some((reply, result)) = terminal_reply {
        let _ = reply.send(result);
    }
}

fn finish_pending_package_activation(
    isolate: &mut JsRuntime,
    domain_control: &Mutex<DomainControlState>,
    snapshot: &Mutex<SnapshotState>,
    instance: u64,
    definition: &V8PreparedDefinition,
    pending: PendingPackageActivation,
    settlement: Result<(), V8ActorError>,
) {
    {
        let mut control = domain_control.lock();
        let index = control
            .parked
            .iter()
            .position(|frame| frame.turn == pending.turn)
            .expect("pending package owns its parked turn");
        assert!(control.active.is_none());
        control.active = Some(control.parked.remove(index));
    }
    let interrupted = complete_actor_turn(domain_control, isolate, pending.turn);
    let settlement = if interrupted {
        push_event(
            &mut snapshot.lock(),
            V8ActorPhase::DomainInterrupted,
            Some(instance),
            Some("hard V8 interrupt".into()),
        );
        Err(V8ActorError::Interrupted { phase: "activate" })
    } else {
        settlement
    };
    if domain_control.lock().interrupted() {
        crate::v8_host::take_correlated_trace(isolate, instance);
        let _ = pending
            .reply
            .send(Err(V8ActorError::Interrupted { phase: "activate" }));
        if let Some(barrier) = pending.barrier {
            barrier.mark_cleaned();
        }
        return;
    }
    if settlement.is_err() {
        drop(isolate.call(&pending.cancel));
    }
    let V8Workload::PackageModulePlugin(package) = &definition.config.workload else {
        unreachable!("only package activation can be pending");
    };
    let aborted = settlement.as_ref().err();
    let result = finish_package_activation(
        isolate,
        instance,
        package,
        settlement
            .as_ref()
            .map(|_| ())
            .map_err(|error| anyhow::anyhow!("{error}")),
    )
    .map_err(|error| V8ActorError::Guest {
        phase: "activate",
        diagnostic: format!("{error:#}"),
    });
    record_activation_result(isolate, snapshot, instance, Some(&result));
    let _ = pending.reply.send(match aborted {
        Some(V8ActorError::StaleGeneration) => Err(V8ActorError::StaleGeneration),
        Some(V8ActorError::Interrupted { .. }) => {
            Err(V8ActorError::Interrupted { phase: "activate" })
        }
        _ => result.map(|_| ()),
    });
    if let Some(barrier) = pending.barrier {
        barrier.mark_cleaned();
    }
}

pub(super) fn refresh_actor_domain_snapshot(isolate: &mut JsRuntime, snapshot: &mut SnapshotState) {
    let FunctionPluginResources {
        effects,
        contexts,
        service_values,
        mixins,
        portable_providers,
        portable_events,
    } = function_plugin_resources(isolate);
    let capability = crate::v8_host::portable_capability_actor_resources(isolate);
    let (effect_callbacks, _) = effect_resources(isolate);
    let effect_children = effect_child_resources(isolate);
    let (
        children,
        created_children,
        closed_children,
        child_records,
        registry_identities,
        js_registry_runtimes,
        js_child_fibers,
    ) = child_fiber_resources(isolate);
    let (
        counters,
        live_dispatch_sessions,
        live_js_event_callbacks,
        live_next_tokens,
        live_portable_event_waterfalls,
    ) = {
        let state = isolate.op_state();
        let state = state.borrow();
        let domain = state.borrow::<crate::v8_host::DomainState>();
        (
            domain.counters(),
            domain.dispatch_sessions.len(),
            domain.event_callbacks.len(),
            domain.consumed_next_tokens.len() + domain.portable_event_next.len(),
            domain.portable_event_waterfalls.len(),
        )
    };
    let total_event_callbacks = live_js_event_callbacks + portable_events;
    snapshot.live_context_handles = counters.live_context_handles;
    snapshot.live_explicit_runtimes = counters.live_runtimes;
    snapshot.created_explicit_runtimes = counters.created_runtimes;
    snapshot.live_function_effects = effects;
    snapshot.live_foreign_contexts = contexts;
    snapshot.live_service_values = service_values;
    snapshot.live_portable_providers = portable_providers;
    update_capability_snapshot(snapshot, capability);
    snapshot.live_dispatch_sessions = live_dispatch_sessions;
    snapshot.live_event_callbacks = total_event_callbacks;
    snapshot.live_event_registrations = total_event_callbacks;
    snapshot.live_next_tokens = live_next_tokens;
    snapshot.live_portable_event_waterfalls = live_portable_event_waterfalls;
    snapshot.live_mixin_registrations = mixins;
    snapshot.live_effect_callbacks = effect_callbacks;
    snapshot.live_effect_children = effect_children;
    snapshot.live_effect_tokens = effect_callbacks;
    snapshot.live_child_fibers = children;
    snapshot.created_child_fibers = created_children;
    snapshot.closed_child_instances = closed_children;
    snapshot.retained_child_records = child_records;
    snapshot.retained_registry_identities = registry_identities;
    snapshot.js_registry_runtime_projections = js_registry_runtimes;
    snapshot.js_child_fiber_projections = js_child_fibers;
}

fn record_activation_result(
    isolate: &mut JsRuntime,
    snapshot: &Mutex<SnapshotState>,
    instance: u64,
    result: Option<&Result<crate::v8_host::FixtureEvaluation, V8ActorError>>,
) {
    let extra_error_trace = if matches!(result, Some(Err(_))) {
        take_recorded_trace(isolate)
    } else {
        None
    };
    let mut snap = snapshot.lock();
    if let Some(Ok(evaluation)) = result {
        if !evaluation.trace.is_null() {
            snap.last_trace = Some(evaluation.trace.clone());
            snap.completed_traces.push(evaluation.trace.clone());
        }
        push_event(&mut snap, V8ActorPhase::TaskCompleted, Some(instance), None);
    } else if let Some(Err(error)) = result {
        if let Some(trace) = extra_error_trace {
            snap.last_trace = Some(trace.clone());
            snap.completed_traces.push(trace);
        }
        push_event(
            &mut snap,
            V8ActorPhase::TaskFailed,
            Some(instance),
            Some(error.to_string()),
        );
    }
    refresh_actor_domain_snapshot(isolate, &mut snap);
}

pub(super) fn complete_actor_turn(
    domain_control: &Mutex<DomainControlState>,
    isolate: &mut JsRuntime,
    turn: u64,
) -> bool {
    if !domain_control
        .lock()
        .active
        .as_ref()
        .is_some_and(|active| active.turn == turn)
    {
        return false;
    }
    #[cfg(feature = "test-support")]
    {
        let mut control = domain_control.lock();
        if std::mem::take(&mut control.panic_on_finish) {
            drop(control);
            panic!("injected actor panic before turn acknowledgement");
        }
    }
    #[cfg(feature = "test-support")]
    let barrier = {
        let mut control = domain_control.lock();
        control.finish_barrier.take()
    };
    #[cfg(feature = "test-support")]
    if let Some(barrier) = barrier {
        barrier.block_actor();
        barrier.mark_cleaned();
    }
    let mut control = domain_control.lock();
    let Some(acknowledgement) = control.finish_turn(turn) else {
        return false;
    };
    if !control.foreground_aborted {
        isolate.v8_isolate().cancel_terminate_execution();
    }
    drop(control);
    let _ = acknowledgement.send(());
    true
}

pub(super) fn push_event(
    snapshot: &mut SnapshotState,
    phase: V8ActorPhase,
    instance: Option<u64>,
    diagnostic: Option<String>,
) {
    snapshot.events.push(V8ActorEvent {
        phase,
        instance,
        diagnostic,
    });
}

pub(super) fn update_capability_snapshot(
    snapshot: &mut SnapshotState,
    observation: crate::v8_host::PortableCapabilityObservation,
) {
    snapshot.live_capability_owned = observation.owned;
    snapshot.live_capability_refs = observation.references;
    snapshot.live_capability_senders = observation.senders;
    snapshot.live_capability_receivers = observation.receivers;
}
