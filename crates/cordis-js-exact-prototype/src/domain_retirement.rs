//! Terminal V8 domain projection retirement and resource observation.

use super::*;

/// Retire disposed pending children and release the closed Domain's projection caches.
/// The actor calls this after it stops accepting commands.
pub(crate) fn retire_terminal_domain_projections(
    runtime: &mut JsRuntime,
) -> Option<v8::Global<v8::Function>> {
    let state = runtime.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<DomainState>();
    let disposed = domain
        .child_records
        .iter()
        .filter_map(|(child, record)| record.context.dispose_complete().then_some(*child))
        .chain(
            domain
                .pending_child_records
                .iter()
                .filter_map(|(child, record)| {
                    cordis_core::__internal::foreign_dispose_complete(&record.handle)
                        .then_some(*child)
                }),
        )
        .collect::<Vec<_>>();
    for child in disposed {
        if let Some(outcome) = retire_child_projections(domain, child).outcome {
            domain
                .retired_children
                .registry_identities
                .extend(outcome.released_registry_identities);
            domain.retired_children.children.extend(
                outcome
                    .released_children
                    .into_iter()
                    .map(|id| id.to_string()),
            );
        }
    }
    if domain.child_records.is_empty()
        && domain.pending_child_records.is_empty()
        && domain.child_external_effect_pending.is_empty()
        && domain.child_effect_replies.is_empty()
        && domain
            .child_external_effect_rx
            .as_ref()
            .is_some_and(|receiver| {
                receiver
                    .try_lock()
                    .is_some_and(|receiver| receiver.is_empty())
            })
    {
        domain.child_external_effect_tx.take();
        domain.child_external_effect_rx.take();
    }
    // Foreign roots have no explicit-runtime release callback. Their caches
    // belong to the Domain and can be released after the last owner is gone.
    domain.retire_terminal_projections = domain.handles.is_empty()
        && domain.runtime_handles.is_empty()
        && domain.runtime_owners.is_empty()
        && domain.foreign_contexts.is_empty()
        && domain.child_records.is_empty()
        && domain.pending_child_records.is_empty();
    if domain.retire_terminal_projections {
        domain.registry_identities.clear();
        domain.root_projections.clear();
        domain.child_realms.clear();
        domain.fiber_projections.clear();
    }
    if domain.retired_children.children.is_empty() && !domain.retire_terminal_projections {
        None
    } else {
        domain.host_pending_child_retirement.clone()
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn observe_domain_ledger(runtime: &mut JsRuntime) -> Value {
    observe_domain_ledger_with_guest(runtime, true)
}

pub(crate) fn observe_domain_ledger_with_guest(
    runtime: &mut JsRuntime,
    guest_available: bool,
) -> Value {
    let state = runtime.op_state();
    let state = state.borrow();
    let domain = state.borrow::<DomainState>();
    let mut ledger = domain.terminal_ledger();
    ledger.package_graph_owners = state
        .try_borrow::<PackageGraphRegistry>()
        .map_or(0, PackageGraphRegistry::owner_count);
    let timer_owners = if guest_available {
        domain.timer_owner_count
    } else {
        None
    };
    let node_timer_inventory = domain.node_timer_inventory.clone();
    let mut fetch_bodies = 0;
    let mut fetch_readers = Some(0);
    let mut fetch_requests = 0;
    for (id, name) in state.resource_table.names() {
        match name.as_ref() {
            "fetchResponse" => {
                fetch_bodies += 1;
                let Ok(response) = state
                    .resource_table
                    .get::<deno_fetch::FetchResponseResource>(id)
                else {
                    fetch_readers = None;
                    continue;
                };
                let reader = deno_core::RcRef::map(&response, |response| &response.response_reader);
                // A read holds the exclusive borrow while it drives the body stream.
                if let Some(count) = &mut fetch_readers
                    && reader.try_borrow().is_none_or(|reader| {
                        matches!(*reader, deno_fetch::FetchResponseReader::BodyReader(_))
                    })
                {
                    *count += 1;
                }
            }
            // Sending takes the request resource out of the table. The cancel
            // handle remains owned by fetch until that request has settled.
            "fetchRequest" | "fetchCancelHandle" => fetch_requests += 1,
            _ => {}
        }
    }
    ledger.fetch_bodies = Some(fetch_bodies);
    ledger.fetch_readers = fetch_readers;
    drop(state);

    use deno_core::stats::{RuntimeActivity, RuntimeActivityStatsFilter};
    let activity = runtime
        .runtime_activity_stats_factory()
        .capture(
            &RuntimeActivityStatsFilter::default()
                .with_timers()
                .with_ops(),
        )
        .dump();
    let mut environment_timers = BTreeSet::new();
    for entry in activity.active {
        match entry {
            RuntimeActivity::Timer(id, _) | RuntimeActivity::Interval(id, _) => {
                environment_timers.insert(id);
            }
            RuntimeActivity::AsyncOp(_, _, "op_fetch_send") => fetch_requests += 1,
            _ => {}
        }
    }
    // Deno's activity stats omit Node system timeouts. Merge their IDs with
    // the stats, leaving the count unknown if the inventory cannot be read.
    ledger.environment_timers = match node_timer_inventory {
        Some(inventory) if guest_available => {
            use futures::FutureExt;
            runtime
                .call(&inventory)
                .now_or_never()
                .and_then(Result::ok)
                .and_then(|ids| {
                    deno_core::scope!(scope, runtime);
                    let ids = v8::Local::new(scope, ids);
                    deno_core::serde_v8::from_v8::<Vec<usize>>(scope, ids).ok()
                })
                .map(|ids| {
                    environment_timers.extend(ids);
                    environment_timers.len()
                })
        }
        Some(_) => None,
        None => Some(environment_timers.len()),
    };
    ledger.fetch_requests = Some(fetch_requests);
    let mut receipt = serde_json::to_value(ledger).expect("resource ledger serializes");
    receipt["environmentTimerOwners"] = serde_json::json!(timer_owners);
    receipt["nativeDescriptorReaders"] = Value::Null;
    receipt["nativeDescriptorWriters"] = Value::Null;
    #[cfg(target_os = "linux")]
    if let Some(registry) = native_descriptors::registry(runtime) {
        receipt["nativeDescriptorReaders"] = Value::from(registry.len());
        receipt["nativeDescriptorWriters"] = Value::from(registry.writer_len());
    }
    receipt
}

#[cfg(feature = "test-support")]
pub(crate) fn observe_verifier_resources(runtime: &mut JsRuntime) -> Value {
    use deno_core::stats::{RuntimeActivity, RuntimeActivityStatsFilter};
    let mut ledger = observe_domain_ledger(runtime);
    if !ledger["environmentTimerOwners"].is_null() {
        let state = runtime.op_state();
        let state = state.borrow();
        ledger["cancelledEnvironmentTimers"] = state
            .borrow::<DomainState>()
            .cancelled_environment_timers
            .into();
    }
    let activity = runtime
        .runtime_activity_stats_factory()
        .capture(&RuntimeActivityStatsFilter::default().with_ops())
        .dump();
    ledger["filesystemInFlight"] = activity
        .active
        .iter()
        .filter(
            |entry| matches!(entry, RuntimeActivity::AsyncOp(_, _, op) if op.starts_with("op_fs_")),
        )
        .count()
        .into();
    ledger
}
