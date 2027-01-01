//! V8 projections of Core Service lookup, publication, and control.

use super::*;

/// Resolve and retain one exact Core-owned portable Service occurrence.
///
/// The returned adapter handle is not availability truth: it owns the exact
/// Core reference, so withdrawal or replacement makes later calls stale.
#[op2]
#[serde]
pub(super) fn op_context_portable_resolve(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[serde] descriptor: PortableContractProjection,
) -> Result<PortableResolveProjection, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_scoped_permission(
        state,
        "service:call",
        &descriptor.service,
    )?;
    let state = state.borrow_mut::<DomainState>();
    let context = state
        .foreign_contexts
        .get(&instance)
        .map(|record| record.context.clone())
        .ok_or_else(|| deno_error::JsErrorBox::type_error("stale foreign Context"))?;
    let next_handle = state
        .next_portable_reference
        .checked_add(1)
        .ok_or_else(|| deno_error::JsErrorBox::generic("portable reference handle overflow"))?;
    let service_name_raw = descriptor.service.clone();
    let (service, contract) = descriptor.into_core().map_err(crate::v8_host::wire_err)?;
    let reference = match context.try_portable(&service, &contract) {
        Ok(reference) => reference,
        Err(error) => {
            return Ok(PortableResolveProjection::Error {
                error: error.into(),
            });
        }
    };
    state.next_portable_reference = next_handle;
    let previous = state.insert_portable_reference(
        next_handle,
        PortableReferenceRecord {
            instance,
            service: service_name_raw,
            reference: Arc::new(reference),
        },
    );
    assert!(previous.is_none(), "portable reference handle collision");
    Ok(PortableResolveProjection::Ok {
        reference: next_handle,
    })
}

fn service_value_provider_state(
    state: &DomainState,
    owner: GuestResourceOwner,
) -> Option<FiberState> {
    match owner {
        GuestResourceOwner::Context(handle) => {
            let record = state.handles.get(&handle)?;
            Some(cordis_core::__internal::foreign_context_fiber_handle(&record.context).state())
        }
        GuestResourceOwner::Foreign(instance) => service_provider_state(state, instance),
    }
}

#[op2(fast)]
pub(super) fn op_context_service_has(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[string] name: String,
    strict: bool,
) -> Result<i32, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_scoped_permission(state, "service:call", &name)?;
    let state = state.borrow::<DomainState>();
    let Some(record) = state.foreign_contexts.get(&instance) else {
        return Ok(-1);
    };
    let name = ServiceName::new(name);
    Ok(
        match record
            .context
            .try_executor_local(&name, &service_contract())
            .and_then(|reference| reference.value())
        {
            Ok(value) if state.service_values.contains_key(&value) => {
                let provider = &state.service_values[&value];
                if strict
                    && service_value_provider_state(state, provider.owner)
                        != Some(FiberState::Active)
                {
                    0
                } else {
                    1
                }
            }
            Ok(_) => -1,
            Err(ExecutorLocalLookupError::Unavailable { .. }) => 0,
            Err(_) => -1,
        },
    )
}

#[op2]
pub(super) fn op_context_service_get<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    state: &mut OpState,
    #[bigint] instance: u64,
    #[string] name: String,
    strict: bool,
) -> Result<v8::Local<'s, v8::Value>, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_scoped_permission(state, "service:call", &name)?;
    let state = state.borrow::<DomainState>();
    let value = state
        .foreign_contexts
        .get(&instance)
        .and_then(|record| {
            record
                .context
                .try_executor_local(&ServiceName::new(name), &service_contract())
                .and_then(|reference| reference.value())
                .ok()
        })
        .and_then(|value| state.service_values.get(&value))
        .filter(|provider| {
            !strict
                || service_value_provider_state(state, provider.owner) == Some(FiberState::Active)
        });
    Ok(match value {
        Some(value) => v8::Local::new(scope, &value.value),
        None => v8::undefined(scope).into(),
    })
}

#[op2]
pub(super) fn op_context_service_provide(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[string] name: String,
    #[scoped] value: v8::Global<v8::Value>,
) -> Result<i32, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_scoped_permission(state, "service:provide", &name)?;
    let context = {
        let state = state.borrow::<DomainState>();
        let Some(record) = state.foreign_contexts.get(&instance) else {
            return Ok(-1);
        };
        record.context.clone()
    };
    let name = ServiceName::new(name);
    let contract = service_contract();
    let bound = match context.bind_executor_local_value(contract.clone()) {
        Ok(bound) => bound,
        Err(_) => return Ok(-1),
    };
    Ok(
        match context.provide_executor_local(name, contract, bound.clone()) {
            Ok(_publication) => {
                state.borrow_mut::<DomainState>().insert_service_value(
                    bound,
                    ServiceValueRecord {
                        owner: GuestResourceOwner::Foreign(instance),
                        value,
                    },
                );
                0
            }
            Err(ExecutorLocalPublishError::DuplicatePublication { .. }) => 1,
            Err(ExecutorLocalPublishError::ContractMismatch { .. }) => 2,
            Err(_) => -1,
        },
    )
}

#[op2]
pub(super) fn op_context_service_set(
    state: &mut OpState,
    #[bigint] instance: u64,
    #[string] name: String,
    #[scoped] value: v8::Global<v8::Value>,
) -> Result<i32, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_scoped_permission(state, "service:provide", &name)?;
    let context = {
        let state = state.borrow::<DomainState>();
        let Some(record) = state.foreign_contexts.get(&instance) else {
            return Ok(-1);
        };
        record.context.clone()
    };
    let name = ServiceName::new(name);
    let contract = service_contract();
    let bound = match context.bind_executor_local_value(contract.clone()) {
        Ok(bound) => bound,
        Err(_) => return Ok(-1),
    };
    Ok(
        match context.set_executor_local(name, contract, bound.clone()) {
            Ok(previous) => {
                let state = state.borrow_mut::<DomainState>();
                state.remove_service_value(&previous);
                state.insert_service_value(
                    bound,
                    ServiceValueRecord {
                        owner: GuestResourceOwner::Foreign(instance),
                        value,
                    },
                );
                0
            }
            Err(ExecutorLocalSetError::Unavailable { .. }) => 1,
            Err(ExecutorLocalSetError::ForeignProvider { .. }) => 2,
            Err(ExecutorLocalSetError::ContractMismatch { .. }) => 3,
            Err(_) => -1,
        },
    )
}

#[op2]
pub(super) fn op_foreign_root_service_get<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    state: &mut OpState,
    root_projection: u32,
    #[string] name: String,
) -> Result<v8::Local<'s, v8::Value>, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_scoped_permission(state, "service:call", &name)?;
    let state = state.borrow::<DomainState>();
    let name = ServiceName::new(name);
    let contract = service_contract();
    let value = state
        .foreign_contexts_by_root
        .get(&root_projection)
        .and_then(|instances| {
            instances.iter().find_map(|instance| {
                state
                    .foreign_contexts
                    .get(instance)?
                    .context
                    .capability()
                    .try_root_executor_local(&name, &contract)
                    .ok()
            })
        })
        .and_then(|value| state.service_values.get(&value));
    Ok(match value {
        Some(value) => v8::Local::new(scope, &value.value),
        None => v8::undefined(scope).into(),
    })
}

#[op2(fast)]
pub(super) fn op_context_root_service_has(
    state: &mut OpState,
    handle: u32,
    #[string] name: String,
    _strict: bool,
) -> Result<i32, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_scoped_permission(state, "service:call", &name)?;
    let state = state.borrow::<DomainState>();
    let Some(record) = state.handles.get(&handle) else {
        return Ok(-1);
    };
    let Ok(context) = capture_foreign_context(&record.context) else {
        return Ok(-1);
    };
    let name = ServiceName::new(name);
    Ok(
        match context
            .try_executor_local(&name, &service_contract())
            .and_then(|reference| reference.value())
        {
            Ok(value) if state.service_values.contains_key(&value) => 1,
            Ok(_) => -1,
            Err(ExecutorLocalLookupError::Unavailable { .. }) => 0,
            Err(_) => -1,
        },
    )
}

#[op2]
pub(super) fn op_context_root_service_get<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    state: &mut OpState,
    handle: u32,
    #[string] name: String,
) -> Result<v8::Local<'s, v8::Value>, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_scoped_permission(state, "service:call", &name)?;
    let state = state.borrow::<DomainState>();
    let value = state
        .handles
        .get(&handle)
        .and_then(|record| capture_foreign_context(&record.context).ok())
        .and_then(|context| {
            context
                .try_executor_local(&ServiceName::new(name), &service_contract())
                .and_then(|reference| reference.value())
                .ok()
        })
        .and_then(|value| state.service_values.get(&value));
    Ok(match value {
        Some(value) => v8::Local::new(scope, &value.value),
        None => v8::undefined(scope).into(),
    })
}

#[op2]
pub(super) fn op_context_root_service_provide(
    state: &mut OpState,
    handle: u32,
    #[string] name: String,
    #[scoped] value: v8::Global<v8::Value>,
) -> Result<u32, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_scoped_permission(state, "service:provide", &name)?;
    let (context, next_token) = {
        let domain = state.borrow::<DomainState>();
        let next_token = domain
            .next_root_service_publication
            .checked_add(1)
            .ok_or_else(|| {
                deno_error::JsErrorBox::generic("root Service publication token overflow")
            })?;
        let Some(record) = domain.handles.get(&handle) else {
            return Ok(0);
        };
        let Ok(context) = capture_foreign_context(&record.context) else {
            return Ok(0);
        };
        (context, next_token)
    };
    let contract = service_contract();
    let Ok(bound) = context.bind_executor_local_value(contract.clone()) else {
        return Ok(0);
    };
    let Ok(publication) =
        context.provide_executor_local(ServiceName::new(name.clone()), contract, bound.clone())
    else {
        return Ok(0);
    };
    let domain = state.borrow_mut::<DomainState>();
    domain.next_root_service_publication = next_token;
    domain.insert_service_value(
        bound.clone(),
        ServiceValueRecord {
            owner: GuestResourceOwner::Context(handle),
            value,
        },
    );
    domain.insert_root_service_publication(
        next_token,
        RootServicePublication {
            handle,
            name,
            value: bound,
            publication,
        },
    );
    Ok(next_token)
}

#[op2(fast)]
pub(super) fn op_context_root_service_remove(
    state: &mut OpState,
    token: u32,
) -> Result<bool, deno_error::JsErrorBox> {
    let maybe_name = state
        .borrow::<DomainState>()
        .root_service_publications
        .get(&token)
        .map(|pub_rec| pub_rec.name.clone());
    match maybe_name {
        Some(ref name) => {
            crate::permissions::check_sandbox_scoped_permission(state, "service:provide", name)?;
        }
        None => {
            crate::permissions::check_sandbox_any_domain_active(state, &["service:provide"])?;
            return Ok(false);
        }
    }
    let state = state.borrow_mut::<DomainState>();
    let Some(publication) = state.remove_root_service_publication(token) else {
        return Ok(false);
    };
    state.remove_service_value(&publication.value);
    Ok(publication.publication.remove().is_ok())
}

#[op2]
pub(super) fn op_context_root_service_set(
    state: &mut OpState,
    handle: u32,
    #[string] name: String,
    #[scoped] value: v8::Global<v8::Value>,
) -> Result<i32, deno_error::JsErrorBox> {
    crate::permissions::check_sandbox_scoped_permission(state, "service:provide", &name)?;
    let context = {
        let state = state.borrow::<DomainState>();
        let Some(record) = state.handles.get(&handle) else {
            return Ok(-1);
        };
        let Ok(context) = capture_foreign_context(&record.context) else {
            return Ok(-1);
        };
        context
    };
    let contract = service_contract();
    let Ok(bound) = context.bind_executor_local_value(contract.clone()) else {
        return Ok(-1);
    };
    Ok(
        match context.set_executor_local(ServiceName::new(name), contract, bound.clone()) {
            Ok(previous) => {
                let state = state.borrow_mut::<DomainState>();
                state.remove_service_value(&previous);
                state.rebind_root_service_publication_value(&previous, bound.clone());
                state.insert_service_value(
                    bound,
                    ServiceValueRecord {
                        owner: GuestResourceOwner::Context(handle),
                        value,
                    },
                );
                0
            }
            Err(ExecutorLocalSetError::Unavailable { .. }) => 1,
            Err(ExecutorLocalSetError::ForeignProvider { .. }) => 2,
            Err(ExecutorLocalSetError::ContractMismatch { .. }) => 3,
            Err(_) => -1,
        },
    )
}
