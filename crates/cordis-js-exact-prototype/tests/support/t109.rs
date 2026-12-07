use cordis_js_exact_prototype::{V8ActorPhase, V8ActorSnapshot, V8ActorTerminal};

pub fn assert_exact_instances_retired(snapshot: &V8ActorSnapshot, expected: usize) {
    let instances_at = |phase| {
        let mut instances = snapshot
            .events()
            .iter()
            .filter(|event| event.phase() == phase)
            .map(|event| event.instance().expect("instance identity"))
            .collect::<Vec<_>>();
        instances.sort_unstable();
        instances
    };
    let allocated = instances_at(V8ActorPhase::InstanceAllocated);
    assert_eq!(allocated.len(), expected, "target instance inventory");
    assert_eq!(
        instances_at(V8ActorPhase::InstanceClosed),
        allocated,
        "each target instance closed exactly once"
    );
    assert_eq!(snapshot.terminal(), V8ActorTerminal::Interrupted);
    assert!(!snapshot.owner_lease_live());
    assert_eq!(snapshot.live_domains(), 0);
    assert_eq!(snapshot.live_domain_leases(), 0);
    assert_eq!(snapshot.live_instances(), 0);
    assert_eq!(snapshot.live_context_handles(), 0);
    assert_eq!(snapshot.live_generation_handles(), 0);
    assert_eq!(snapshot.live_explicit_runtimes(), 0);
    assert_eq!(snapshot.live_function_effects(), 0);
    assert_eq!(snapshot.live_effect_callbacks(), 0);
    assert_eq!(snapshot.live_effect_children(), 0);
    assert_eq!(snapshot.live_effect_tokens(), 0);
    assert_eq!(snapshot.live_foreign_contexts(), 0);
    assert_eq!(snapshot.live_service_values(), 0);
    assert_eq!(snapshot.live_portable_providers(), 0);
    assert_eq!(snapshot.live_portable_invocations(), 0);
    assert_eq!(snapshot.live_portable_event_waterfalls(), 0);
    assert_eq!(snapshot.live_dispatch_sessions(), 0);
    assert_eq!(snapshot.live_event_callbacks(), 0);
    assert_eq!(snapshot.live_event_registrations(), 0);
    assert_eq!(snapshot.live_next_tokens(), 0);
    assert_eq!(snapshot.live_prepared_configs(), 0);
    assert_eq!(snapshot.live_isolate_handles(), 0);
    assert_eq!(snapshot.unjoined_actor_threads(), 0);
}
