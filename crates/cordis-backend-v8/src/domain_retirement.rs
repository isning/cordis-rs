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
    domain.drain_retired_capability_providers();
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
    domain.maybe_retire_child_external_effect_bridge();
    // Foreign roots have no explicit-runtime release callback. Their caches
    // belong to the Domain and can be released after the last owner is gone.
    domain.retire_terminal_projections = domain.handles.is_empty()
        && domain.runtime_handles.is_empty()
        && domain.runtime_owners.is_empty()
        && domain.foreign_contexts.is_empty()
        && domain.child_records.is_empty()
        && domain.pending_child_records.is_empty();
    if domain.retire_terminal_projections {
        domain.clear_registry_identities();
        domain.clear_root_projections();
        domain.child_realms.clear();
        domain.fiber_projections.clear();
    }
    if domain.retired_children.children.is_empty() && !domain.retire_terminal_projections {
        None
    } else {
        domain.host_pending_child_retirement.clone()
    }
}

pub(crate) fn observe_domain_ledger(runtime: &mut JsRuntime, guest_available: bool) -> Value {
    let (mut ledger, timer_owners, node_timer_inventory) = {
        let state_rc = runtime.op_state();
        state_rc
            .borrow_mut()
            .borrow_mut::<DomainState>()
            .drain_retired_capability_providers();
        let state = state_rc.borrow();
        let domain = state.borrow::<DomainState>();
        let ledger = DomainState::terminal_ledger_from_op_state(&state);
        let timer_owners = if guest_available {
            domain.timer_owner_count
        } else {
            None
        };
        let node_timer_inventory = domain.node_timer_inventory.clone();
        (ledger, timer_owners, node_timer_inventory)
    };
    let mut fetch_requests = 0;
    {
        let state = runtime.op_state();
        let state = state.borrow();
        let mut fetch_bodies = 0;
        let mut fetch_readers = Some(0);
        for (id, name) in state.resource_table.names() {
            match name.as_ref() {
                "fetchResponse" => {
                    fetch_bodies += 1;
                    #[cfg(feature = "node-compat")]
                    {
                        let Ok(response) = state
                            .resource_table
                            .get::<deno_fetch::FetchResponseResource>(id)
                        else {
                            fetch_readers = None;
                            continue;
                        };
                        let reader =
                            deno_core::RcRef::map(&response, |response| &response.response_reader);
                        // A read holds the exclusive borrow while it drives the body stream.
                        if let Some(count) = &mut fetch_readers
                            && reader.try_borrow().is_none_or(|reader| {
                                matches!(*reader, deno_fetch::FetchResponseReader::BodyReader(_))
                            })
                        {
                            *count += 1;
                        }
                    }
                    #[cfg(not(feature = "node-compat"))]
                    {
                        let _ = id;
                        fetch_readers = None;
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
    }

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
    let mut ledger = observe_domain_ledger(runtime, true);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domain_resource_ledger_is_zero_checks_every_field_without_heap_allocation() {
        let baseline = DomainResourceLedger::default();
        assert!(baseline.is_zero());

        struct PerturbationCase {
            name: &'static str,
            mutate: fn(&mut DomainResourceLedger),
            expect_zero: bool,
        }
        let cases: &[PerturbationCase] = &[
            PerturbationCase {
                name: "explicit_zero_optionals",
                mutate: |l| {
                    l.environment_timers = Some(0);
                    l.fetch_bodies = Some(0);
                    l.fetch_readers = Some(0);
                    l.fetch_requests = Some(0);
                },
                expect_zero: true,
            },
            PerturbationCase {
                name: "context_handles",
                mutate: |l| l.context_handles = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "runtimes",
                mutate: |l| l.runtimes = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "runtime_owners",
                mutate: |l| l.runtime_owners = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "foreign_contexts",
                mutate: |l| l.foreign_contexts = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "child_fibers",
                mutate: |l| l.child_fibers = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "pending_child_fibers",
                mutate: |l| l.pending_child_fibers = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "child_realms",
                mutate: |l| l.child_realms = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "registry_identities",
                mutate: |l| l.registry_identities = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "root_projections",
                mutate: |l| l.root_projections = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "fiber_projections",
                mutate: |l| l.fiber_projections = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "js_registry_projections",
                mutate: |l| l.js_registry_projections = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "js_child_projections",
                mutate: |l| l.js_child_projections = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "js_root_projections",
                mutate: |l| l.js_root_projections = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "effect_generations",
                mutate: |l| l.effect_generations = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "root_effect_groups",
                mutate: |l| l.root_effect_groups = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "effect_callbacks",
                mutate: |l| l.effect_callbacks = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "effect_children",
                mutate: |l| l.effect_children = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "effect_replies",
                mutate: |l| l.effect_replies = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "external_effect_claims",
                mutate: |l| l.external_effect_claims = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "external_effect_bridge_handles",
                mutate: |l| l.external_effect_bridge_handles = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "event_callbacks",
                mutate: |l| l.event_callbacks = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "event_hubs",
                mutate: |l| l.event_hubs = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "dispatch_sessions",
                mutate: |l| l.dispatch_sessions = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "pending_invocations",
                mutate: |l| l.pending_invocations = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "consumed_next_tokens",
                mutate: |l| l.consumed_next_tokens = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "function_plugin_effects",
                mutate: |l| l.function_plugin_effects = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "prepared_config_values",
                mutate: |l| l.prepared_config_values = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "package_graph_leases",
                mutate: |l| l.package_graph_leases = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "package_graph_owners",
                mutate: |l| l.package_graph_owners = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "service_values",
                mutate: |l| l.service_values = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "portable_references",
                mutate: |l| l.portable_references = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "portable_providers",
                mutate: |l| l.portable_providers = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "portable_provider_invocations",
                mutate: |l| l.portable_provider_invocations = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "portable_capability_owned",
                mutate: |l| l.portable_capability_owned = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "portable_capability_refs",
                mutate: |l| l.portable_capability_refs = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "portable_capability_senders",
                mutate: |l| l.portable_capability_senders = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "portable_capability_receivers",
                mutate: |l| l.portable_capability_receivers = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "portable_event_callbacks",
                mutate: |l| l.portable_event_callbacks = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "portable_event_invocation",
                mutate: |l| l.portable_event_invocation = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "portable_event_waterfalls",
                mutate: |l| l.portable_event_waterfalls = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "portable_event_next",
                mutate: |l| l.portable_event_next = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "portable_event_next_failures",
                mutate: |l| l.portable_event_next_failures = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "portable_event_failure_receipts",
                mutate: |l| l.portable_event_failure_receipts = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "root_service_publications",
                mutate: |l| l.root_service_publications = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "mixin_registrations",
                mutate: |l| l.mixin_registrations = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "loader_entries",
                mutate: |l| l.loader_entries = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "diagnostic_records",
                mutate: |l| l.diagnostic_records = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "active_instance",
                mutate: |l| l.active_instance = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "effect_outcomes",
                mutate: |l| l.effect_outcomes = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "pending_trace",
                mutate: |l| l.pending_trace = 1,
                expect_zero: false,
            },
            PerturbationCase {
                name: "environment_timers",
                mutate: |l| l.environment_timers = Some(1),
                expect_zero: false,
            },
            PerturbationCase {
                name: "fetch_bodies",
                mutate: |l| l.fetch_bodies = Some(1),
                expect_zero: false,
            },
            PerturbationCase {
                name: "fetch_readers",
                mutate: |l| l.fetch_readers = Some(1),
                expect_zero: false,
            },
            PerturbationCase {
                name: "fetch_requests",
                mutate: |l| l.fetch_requests = Some(1),
                expect_zero: false,
            },
        ];
        for case in cases {
            let mut ledger = DomainResourceLedger::default();
            (case.mutate)(&mut ledger);
            assert_eq!(ledger.is_zero(), case.expect_zero, "field={}", case.name);
        }
    }
}
