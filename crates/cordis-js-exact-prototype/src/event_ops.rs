//! Exact JavaScript Event listener projection and dispatch into Core.

use std::collections::BTreeSet;

use super::*;
use crate::permissions::ForeignEventTarget;

fn fixed_dispatch_mode_event_name(mode: &str) -> Option<&'static str> {
    match mode {
        "emit" | "parallel" | "serial" => Some(EventModes::NAME),
        "bail" => Some(BailModes::NAME),
        "waterfall" => Some(WaterfallModes::NAME),
        "listener-emit" | "listener-parallel" => Some(ListenerRouting::NAME),
        "mutation-emit" => Some(MutationEmit::NAME),
        "mutation-parallel" => Some(MutationParallel::NAME),
        "mutation-query" => Some(MutationQuery::NAME),
        "mutation-waterfall" => Some(MutationWaterfall::NAME),
        "around-next" => Some(AroundNext::NAME),
        "r5-event-emit" | "r5-event-query" => Some(R5Event::NAME),
        "r5-nested-emit" => Some(R5Nested::NAME),
        "r5-mutation-emit" => Some(R5Mutation::NAME),
        "r5-parallel-error" => Some(R5ParallelError::NAME),
        "r5-flow" => Some(R5Flow::NAME),
        "r5-double-next" => Some(R5DoubleNext::NAME),
        _ => None,
    }
}

#[op2]
pub(super) fn op_event_on(
    state: &mut OpState,
    handle: u32,
    #[string] event: String,
    #[scoped] callback: v8::Global<v8::Function>,
    prepend: bool,
    global: bool,
    once: bool,
) -> Result<u32, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_scoped_permission(state, "event:subscribe", &event)?;
    let state = state.borrow_mut::<DomainState>();
    state.event_profile_observed = true;
    let entry = state
        .handles
        .get(&handle)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale Context handle"))?;
    let runtime = GuestEventRuntime::Fixture(entry.runtime);
    let context = entry.context.clone();
    let callback_id = state
        .next_callback
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("event callback handle overflow"))?;
    let hub = Arc::clone(
        state
            .event_hubs
            .entry(runtime)
            .or_insert_with(|| Arc::new(GuestInvocationHub::default())),
    );
    let mut options = ListenerOptions::default();
    if prepend {
        options = options.prepend();
    }
    if global {
        options = options.global();
    }
    if once {
        options = options.once();
    }
    let registration = match event.as_str() {
        EventModes::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<EventModes, _>(
                responder(move |_, ()| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke(callback_id).await }
                }),
                options,
            )
        }
        BailModes::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<BailModes, _>(
                responder(move |_, ()| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke(callback_id).await }
                }),
                options,
            )
        }
        WaterfallModes::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<WaterfallModes, _>(
                around(move |_, (), next| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke_around(callback_id, next).await }
                }),
                options,
            )
        }
        ListenerRouting::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<ListenerRouting, _>(
                responder(move |_, ()| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke(callback_id).await }
                }),
                options,
            )
        }
        MutationEmit::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<MutationEmit, _>(
                responder(move |_, ()| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke(callback_id).await }
                }),
                options,
            )
        }
        MutationParallel::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<MutationParallel, _>(
                responder(move |_, ()| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke(callback_id).await }
                }),
                options,
            )
        }
        MutationQuery::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<MutationQuery, _>(
                responder(move |_, ()| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke(callback_id).await }
                }),
                options,
            )
        }
        MutationWaterfall::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<MutationWaterfall, _>(
                around(move |_, (), next| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke_around(callback_id, next).await }
                }),
                options,
            )
        }
        AroundNext::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<AroundNext, _>(
                around(move |_, (), next| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke_around(callback_id, next).await }
                }),
                options,
            )
        }
        R5Event::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<R5Event, _>(
                responder(move |_, ()| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke(callback_id).await }
                }),
                options,
            )
        }
        R5Nested::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<R5Nested, _>(
                responder(move |_, ()| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke(callback_id).await }
                }),
                options,
            )
        }
        R5Mutation::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<R5Mutation, _>(
                responder(move |_, ()| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke(callback_id).await }
                }),
                options,
            )
        }
        R5ParallelError::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<R5ParallelError, _>(
                responder(move |_, ()| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke(callback_id).await }
                }),
                options,
            )
        }
        R5Flow::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<R5Flow, _>(
                around(move |_, (), next| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke_around(callback_id, next).await }
                }),
                options,
            )
        }
        R5DoubleNext::NAME => {
            let hub = Arc::clone(&hub);
            context.on_with::<R5DoubleNext, _>(
                around(move |_, (), next| {
                    let hub = Arc::clone(&hub);
                    async move { hub.invoke_around(callback_id, next).await }
                }),
                options,
            )
        }
        _ => {
            return Err(deno_error::JsErrorBox::type_error(format!(
                "unsupported event in the fixed bridge: {event}"
            )));
        }
    }
    .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))?;
    state.next_callback = callback_id;
    state.insert_event_callback(
        callback_id,
        GuestCallbackHandle {
            runtime,
            foreign_owner: None,
            once,
            permission_scope: Some(event),
            registration,
            callback,
        },
    );
    Ok(callback_id)
}

// Foreign Contexts share the same Core EventStore and the same synchronous
// session driver as explicit Contexts. Only opaque callback handles live here.
#[op2]
pub(super) fn op_foreign_event_on(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[string] event: String,
    #[scoped] callback: v8::Global<v8::Function>,
    prepend: bool,
    global: bool,
    once: bool,
) -> Result<u32, deno_error::JsErrorBox> {
    let target = ForeignEventTarget::parse(&event)?;
    crate::permissions::check_foreign_event_subscribe(state, &target)?;
    let state = state.borrow_mut::<DomainState>();
    let record = state
        .foreign_contexts
        .get(&instance)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale foreign Context"))?;
    let runtime = GuestEventRuntime::Foreign(record.root_projection);
    let context = record.context.clone();
    let callback_id = state
        .next_callback
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("event callback handle overflow"))?;
    let domain_event = state.foreign_event_name(&event)?;
    state.event_profile_observed = true;
    let hub = state.event_hubs.entry(runtime).or_default().clone();
    let mut options = ListenerOptions::default();
    if prepend {
        options = options.prepend();
    }
    if global {
        options = options.global();
    }
    if once {
        options = options.once();
    }
    let plain = Arc::clone(&hub);
    let registration = context
        .on_dynamic_named::<ExactJsEvent, _, _, _, _, _, _>(
            domain_event,
            move |_, ()| {
                let hub = Arc::clone(&plain);
                async move { hub.invoke(callback_id).await }
            },
            move |_, (), next| {
                let hub = Arc::clone(&hub);
                async move { hub.invoke_around(callback_id, next).await }
            },
            options,
        )
        .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))?;
    state.next_callback = callback_id;
    state.insert_event_callback(
        callback_id,
        GuestCallbackHandle {
            runtime,
            foreign_owner: Some(instance),
            once,
            permission_scope: target.permission_scope(),
            registration,
            callback,
        },
    );
    Ok(callback_id)
}

#[op2]
#[serde]
pub(super) fn op_foreign_event_candidate(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[string] event: String,
    epoch: u32,
    index: u32,
) -> Result<Option<(u32, usize, u32)>, deno_error::JsErrorBox> {
    let target = ForeignEventTarget::parse(&event)?;
    crate::permissions::check_foreign_event_emit(state, &target)?;
    let state = state.borrow_mut::<DomainState>();
    let record = state
        .foreign_contexts
        .get(&instance)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale foreign Context"))?;
    let runtime = GuestEventRuntime::Foreign(record.root_projection);
    let context = record.context.clone();
    let event = state.foreign_event_name(&event)?;
    let candidate = context
        .named_emit_candidate::<ExactJsEvent>(
            event,
            std::num::NonZeroU32::new(epoch),
            index as usize,
        )
        .map_err(|error| deno_error::JsErrorBox::type_error(error.to_string()))?;
    Ok(candidate.and_then(|(epoch, len, id)| {
        state
            .event_callbacks_by_correlation
            .get(&(runtime, id))
            .map(|&callback| (epoch.get(), len, callback))
    }))
}

#[op2]
#[serde]
pub(super) fn op_foreign_event_emit(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[string] event: String,
    #[serde] selected: Option<Vec<u32>>,
) -> Result<GuestDispatchStep, deno_error::JsErrorBox> {
    let target = ForeignEventTarget::parse(&event)?;
    crate::permissions::check_foreign_event_emit(state, &target)?;
    let state = state.borrow_mut::<DomainState>();
    let record = state
        .foreign_contexts
        .get(&instance)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale foreign Context"))?;
    let runtime = GuestEventRuntime::Foreign(record.root_projection);
    let context = record.context.clone();
    let event = state.foreign_event_name(&event)?;
    let selected: Option<Vec<_>> = selected.map(|callbacks| {
        callbacks
            .into_iter()
            .filter_map(|id| state.event_callbacks.get(&id))
            .filter(|entry| entry.runtime == runtime)
            .map(|entry| entry.registration.correlation_id())
            .collect()
    });
    let future = Box::pin(async move {
        let result = context
            .emit_named::<ExactJsEvent>(event, (), selected.as_deref())
            .await;
        GuestDispatchCompletion::ForeignEmit(result.is_ok())
    });
    start_guest_dispatch(state, runtime, future)
}

// Root projections do not own a foreign generation. Named events are
// unscoped, so borrow one live generation in the same runtime for admission.
#[op2(fast)]
#[bigint]
pub(super) fn op_foreign_root_event_anchor(
    state: &mut OpState,
    root_projection: u32,
) -> Result<u64, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_any_domain_active(state, &["event:emit", "event:subscribe"])?;
    let domain = state.borrow::<DomainState>();
    Ok(domain
        .foreign_contexts_by_root
        .get(&root_projection)
        .and_then(|instances| {
            instances.iter().copied().find(|instance| {
                domain
                    .foreign_contexts
                    .get(instance)
                    .is_some_and(|record| record.generation.validate().is_ok())
            })
        })
        .unwrap_or(0))
}

#[op2(fast)]
pub(super) fn op_event_off(
    state: &mut OpState,
    callback: u32,
) -> Result<bool, deno_error::JsErrorBox> {
    let scope_info = state
        .borrow::<DomainState>()
        .event_callbacks
        .get(&callback)
        .map(|entry| (entry.once, entry.permission_scope.clone()));
    match scope_info {
        Some((true, Some(ref scope))) => {
            crate::permissions::check_sandbox_any_scoped_permission(
                state,
                &[("event:subscribe", scope), ("event:emit", scope)],
            )?;
        }
        Some((false, Some(ref scope))) => {
            crate::permissions::check_sandbox_scoped_permission(state, "event:subscribe", scope)?;
        }
        Some((true, None)) => {
            crate::permissions::check_sandbox_any_domain_active(
                state,
                &["event:subscribe", "event:emit"],
            )?;
        }
        Some((false, None)) => {
            crate::permissions::check_sandbox_domain_active(state, "event:subscribe")?;
        }
        None => {
            crate::permissions::check_sandbox_any_domain_active(
                state,
                &["event:subscribe", "event:emit"],
            )?;
            return Ok(false);
        }
    }
    let state = state.borrow_mut::<DomainState>();
    let Some(entry) = state.remove_event_callback(callback) else {
        return Ok(false);
    };
    Ok(entry.registration.remove())
}

#[op2]
pub(super) fn op_event_callback(
    state: &mut OpState,
    callback: u32,
) -> Result<v8::Global<v8::Function>, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_any_domain_active(state, &["event:emit", "event:subscribe"])?;
    state
        .borrow::<DomainState>()
        .event_callbacks
        .get(&callback)
        .map(|handle| handle.callback.clone())
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale event callback handle"))
}

fn make_dispatch_future(
    context: Context,
    mode: &str,
    routing: Routing,
) -> Result<GuestDispatchFuture> {
    match mode {
        "emit" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Emit(context.emit::<EventModes>(routing, ()).await)
        })),
        "parallel" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Parallel(
                context.emit_parallel::<EventModes>(routing, ()).await,
            )
        })),
        "serial" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Serial(context.query::<EventModes>(routing, ()).await)
        })),
        "bail" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Serial(context.query::<BailModes>(routing, ()).await)
        })),
        "waterfall" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Waterfall(
                context
                    .waterfall::<WaterfallModes, _, _, GuestListenerFailure>(
                        routing,
                        (),
                        |()| async { Ok(()) },
                    )
                    .await,
            )
        })),
        "listener-emit" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Emit(context.emit::<ListenerRouting>(routing, ()).await)
        })),
        "listener-parallel" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Parallel(
                context.emit_parallel::<ListenerRouting>(routing, ()).await,
            )
        })),
        "mutation-emit" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Emit(context.emit::<MutationEmit>(routing, ()).await)
        })),
        "mutation-parallel" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Parallel(
                context.emit_parallel::<MutationParallel>(routing, ()).await,
            )
        })),
        "mutation-query" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Serial(context.query::<MutationQuery>(routing, ()).await)
        })),
        "mutation-waterfall" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Waterfall(
                context
                    .waterfall::<MutationWaterfall, _, _, GuestListenerFailure>(
                        routing,
                        (),
                        |()| async { Ok(()) },
                    )
                    .await,
            )
        })),
        "around-next" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Waterfall(
                context
                    .waterfall::<AroundNext, _, _, GuestListenerFailure>(routing, (), |()| async {
                        Ok(())
                    })
                    .await,
            )
        })),
        "r5-event-emit" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Emit(context.emit::<R5Event>(routing, ()).await)
        })),
        "r5-event-query" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Serial(context.query::<R5Event>(routing, ()).await)
        })),
        "r5-nested-emit" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Emit(context.emit::<R5Nested>(routing, ()).await)
        })),
        "r5-mutation-emit" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Emit(context.emit::<R5Mutation>(routing, ()).await)
        })),
        "r5-parallel-error" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Parallel(
                context.emit_parallel::<R5ParallelError>(routing, ()).await,
            )
        })),
        "r5-flow" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Waterfall(
                context
                    .waterfall::<R5Flow, _, _, GuestListenerFailure>(routing, (), |()| async {
                        Ok(())
                    })
                    .await,
            )
        })),
        "r5-double-next" => Ok(Box::pin(async move {
            GuestDispatchCompletion::Waterfall(
                context
                    .waterfall::<R5DoubleNext, _, _, GuestListenerFailure>(
                        routing,
                        (),
                        |()| async { Ok(()) },
                    )
                    .await,
            )
        })),
        _ => anyhow::bail!("unsupported fixed-fixture dispatch mode: {mode}"),
    }
}

fn drive_dispatch(
    state: &mut DomainState,
    session_id: u32,
    mut session: GuestDispatchSession,
) -> Result<GuestDispatchStep> {
    match session.session.drive() {
        Ok(GuestDispatchCompletion::Emit(result))
        | Ok(GuestDispatchCompletion::Parallel(result))
        | Ok(GuestDispatchCompletion::Waterfall(result)) => Ok(GuestDispatchStep {
            session: session_id,
            status: if result.is_ok() { "complete" } else { "failed" },
            invocations: Vec::new(),
            continuation: None,
        }),
        Ok(GuestDispatchCompletion::ForeignEmit(succeeded)) => Ok(GuestDispatchStep {
            session: session_id,
            status: if succeeded { "complete" } else { "failed" },
            invocations: Vec::new(),
            continuation: None,
        }),
        Ok(GuestDispatchCompletion::Serial(result)) => Ok(GuestDispatchStep {
            session: session_id,
            status: match result {
                Ok(QueryOutcome::Miss) => "complete",
                Ok(QueryOutcome::Answer(())) => "answer",
                Err(_) => "failed",
            },
            invocations: Vec::new(),
            continuation: None,
        }),
        Err(SyncDispatchError::Pending) => {
            let hub = state
                .event_hubs
                .get(&session.runtime)
                .ok_or_else(|| anyhow::anyhow!("dispatch runtime retired"))?;
            let requests = hub.drain();
            let mut continuations = hub.drain_continuations();
            if !requests.is_empty() && !continuations.is_empty() {
                anyhow::bail!("dispatch yielded callbacks and continuations together");
            }
            if continuations.len() > 1 {
                anyhow::bail!("dispatch yielded multiple waterfall continuations");
            }
            let invocations = requests
                .into_iter()
                .map(|request| {
                    let invocation = GuestInvocation {
                        id: request.id(),
                        callback: request.callback(),
                        kind: request.kind(),
                    };
                    state
                        .pending_invocations
                        .insert((session_id, request.id()), request);
                    invocation
                })
                .collect::<Vec<_>>();
            let continuation = continuations.pop().map(|continuation| {
                let (failed, diagnostic) = match continuation.result {
                    Ok(()) => (false, String::new()),
                    Err(error) => (true, error.to_string()),
                };
                GuestContinuation {
                    id: continuation.id,
                    failed,
                    diagnostic,
                }
            });
            if invocations.is_empty() && continuation.is_none() {
                anyhow::bail!("pending dispatch produced no guest work");
            }
            state.insert_dispatch_session(session_id, session);
            Ok(GuestDispatchStep {
                session: session_id,
                status: if continuation.is_some() {
                    "next"
                } else {
                    "pending"
                },
                invocations,
                continuation,
            })
        }
        Err(SyncDispatchError::Completed) => {
            anyhow::bail!("completed dispatch session was driven again")
        }
        Err(error) => anyhow::bail!(error.to_string()),
    }
}

#[op2]
#[serde]
pub(super) fn op_event_start(
    state: &mut OpState,
    handle: u32,
    #[string] mode: String,
    routing_handle: u32,
) -> Result<GuestDispatchStep, deno_error::JsErrorBox> {
    if let Some(event_name) = fixed_dispatch_mode_event_name(&mode) {
        crate::permissions::check_sandbox_scoped_permission(state, "event:emit", event_name)?;
    } else {
        crate::permissions::check_sandbox_any_domain_active(state, &["event:emit"])?;
        return Err(deno_error::JsErrorBox::type_error(format!(
            "unsupported fixed-fixture dispatch mode: {mode}"
        )));
    }
    let state = state.borrow_mut::<DomainState>();
    state.event_profile_observed = true;
    let entry = state
        .handles
        .get(&handle)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale Context handle"))?;
    let runtime = GuestEventRuntime::Fixture(entry.runtime);
    let context = entry.context.clone();
    let routing = if routing_handle == 0 {
        Routing::Unscoped
    } else {
        let route = state
            .handles
            .get(&routing_handle)
            .ok_or_else(|| deno_error::JsErrorBox::type_error("stale routing Context handle"))?;
        if GuestEventRuntime::Fixture(route.runtime) != runtime {
            return Err(deno_error::JsErrorBox::type_error(
                "routing Context belongs to another Runtime",
            ));
        }
        Routing::Scoped(route.context.scope())
    };
    let future = make_dispatch_future(context, &mode, routing)
        .map_err(|error| deno_error::JsErrorBox::type_error(error.to_string()))?;
    start_guest_dispatch(state, runtime, future)
}

fn start_guest_dispatch(
    state: &mut DomainState,
    runtime: GuestEventRuntime,
    future: GuestDispatchFuture,
) -> Result<GuestDispatchStep, deno_error::JsErrorBox> {
    state.next_dispatch_session = state
        .next_dispatch_session
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("dispatch session overflow"))?;
    let session_id = state.next_dispatch_session;
    drive_dispatch(
        state,
        session_id,
        GuestDispatchSession {
            runtime,
            // This synchronous V8 turn can suspend only for a guest callback.
            // Tokio's task budget cannot yield through the op boundary.
            session: SyncDispatchSession::new(tokio::task::unconstrained(future)),
        },
    )
    .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))
}

#[op2]
#[serde]
pub(super) fn op_event_resume(
    state: &mut OpState,
    session: u32,
    #[serde] outcomes: Vec<GuestInvocationOutcome>,
) -> Result<GuestDispatchStep, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_any_domain_active(state, &["event:emit", "event:subscribe"])?;
    let state = state.borrow_mut::<DomainState>();
    let mut seen = BTreeSet::new();
    for outcome in &outcomes {
        let key = (session, outcome.id);
        if !seen.insert(key) || !state.pending_invocations.contains_key(&key) {
            return Err(deno_error::JsErrorBox::type_error(
                "unknown or duplicate event invocation",
            ));
        }
    }
    for outcome in outcomes {
        let request = state
            .pending_invocations
            .remove(&(session, outcome.id))
            .expect("event invocation was checked before removal");
        let callback = request.callback();
        // Selection consumes the Core once registration. Retire its guest
        // handle even if the dispatch drops its response receiver.
        if state
            .event_callbacks
            .get(&callback)
            .is_some_and(|entry| entry.once)
        {
            state.remove_event_callback(callback);
        }
        match request {
            GuestInvocationRequest::Responder(request) => {
                let result = if outcome.failed {
                    Err(GuestListenerFailure(outcome.diagnostic))
                } else {
                    Ok(outcome.answered)
                };
                request
                    .reply
                    .send(result)
                    .map_err(|_| deno_error::JsErrorBox::generic("dispatch invocation retired"))?;
            }
            GuestInvocationRequest::Around(request) => {
                let result = if outcome.failed {
                    Err(GuestListenerFailure(outcome.diagnostic))
                } else {
                    Ok(())
                };
                request
                    .commands
                    .send(GuestAroundCommand::Complete(result))
                    .map_err(|_| deno_error::JsErrorBox::generic("dispatch invocation retired"))?;
            }
        }
    }
    let session_state = state
        .remove_dispatch_session(session)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("unknown dispatch session"))?;
    drive_dispatch(state, session, session_state)
        .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))
}

#[op2]
#[serde]
pub(super) fn op_event_next(
    state: &mut OpState,
    session: u32,
    invocation: u32,
) -> Result<GuestDispatchStep, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_any_domain_active(state, &["event:emit", "event:subscribe"])?;
    let state = state.borrow_mut::<DomainState>();
    if state
        .consumed_next_tokens
        .contains_key(&(session, invocation))
    {
        return Err(deno_error::JsErrorBox::generic(
            "next() called multiple times",
        ));
    }
    let commands = match state
        .pending_invocations
        .get(&(session, invocation))
        .ok_or_else(|| deno_error::JsErrorBox::type_error("unknown event invocation"))?
    {
        GuestInvocationRequest::Around(request) => request.commands.clone(),
        GuestInvocationRequest::Responder(_) => {
            return Err(deno_error::JsErrorBox::type_error(
                "event invocation has no waterfall continuation",
            ));
        }
    };
    let session_runtime = state
        .dispatch_sessions
        .get(&session)
        .map(|s| s.runtime)
        .ok_or_else(|| deno_error::JsErrorBox::type_error("unknown dispatch session"))?;
    let owner = match state.active_instance {
        Some(instance) => ConsumedTokenOwner::ForeignInstance(instance),
        None => match session_runtime {
            GuestEventRuntime::Fixture(runtime) => {
                match state.runtime_owners.get(&runtime).copied().flatten() {
                    Some(instance) => ConsumedTokenOwner::ForeignInstance(instance),
                    None => ConsumedTokenOwner::StandaloneRuntime(runtime),
                }
            }
            GuestEventRuntime::Foreign(root_proj) => state
                .foreign_contexts_by_root
                .get(&root_proj)
                .and_then(|set| set.iter().next().copied())
                .map(ConsumedTokenOwner::ForeignInstance)
                .ok_or_else(|| {
                    deno_error::JsErrorBox::type_error("dispatch session owner retired")
                })?,
        },
    };
    commands
        .send(GuestAroundCommand::Next)
        .map_err(|_| deno_error::JsErrorBox::generic("dispatch invocation retired"))?;
    state.insert_consumed_next_token((session, invocation), owner);
    let session_state = state
        .remove_dispatch_session(session)
        .expect("dispatch session was checked before removal");
    drive_dispatch(state, session, session_state)
        .map_err(|error| deno_error::JsErrorBox::generic(error.to_string()))
}
