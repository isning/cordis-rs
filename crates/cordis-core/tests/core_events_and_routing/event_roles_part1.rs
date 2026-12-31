use super::*;

#[test]
fn conflicting_registration_contract_fails_without_constructing_state() {
    let ctx = Context::new();
    ctx.on::<Ping, _>(observer_sync(|_, _| Ok::<(), Infallible>(())))
        .unwrap();

    let factories = Arc::new(AtomicUsize::new(0));
    let count = factories.clone();
    let result = ctx.on::<SameNameDifferentContract, _>(observer_sync(with_state(
        move || count.fetch_add(1, Ordering::SeqCst),
        |_, _state, _| Ok::<(), Infallible>(()),
    )));
    assert!(matches!(
        result,
        Err(
            cordis_core::event::ListenerRegistrationError::EventContractMismatch {
                ref event
            }
        ) if event == "issue31/ping"
    ));
    assert_eq!(factories.load(Ordering::SeqCst), 0);
}

harness::cordis_test! {
async fn foreign_scope_fails_before_event_contract_binding() {
    let local = Context::new();
    let foreign = Context::new();

    assert!(matches!(
        local
            .emit::<Ping>(Routing::Scoped(foreign.scope()), 1)
            .await,
        Err(DispatchError::ForeignScope)
    ));

    // If the rejected foreign routing had touched the local contract table,
    // this different same-name contract would now fail with mismatch.
    local
        .emit::<SameNameDifferentContract>(Routing::Unscoped, "first-local-binding".to_owned())
        .await
        .unwrap();
}

async fn intercept_derivation_does_not_change_scope_routing() {
    let root = Context::new();
    let scoped = root.with_child_scope();
    let intercepted = scoped.with_intercept::<ConfigProbe>(9);
    let sibling = root.with_child_scope();
    let hits = Arc::new(AtomicUsize::new(0));
    let callback_hits = hits.clone();

    intercepted
        .on::<Ping, _>(observer_sync(move |_, _| {
            callback_hits.fetch_add(1, Ordering::SeqCst);
            Ok::<(), Infallible>(())
        }))
        .unwrap();

    // Dispatching at the pre-intercept Scope must still reach a registration
    // made through the intercepted view. A hidden child-Scope derivation would
    // turn that registration into a descendant and this assertion would fail.
    root.emit::<Ping>(Routing::Scoped(scoped.scope()), 1)
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    root.emit::<Ping>(Routing::Scoped(sibling.scope()), 2)
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}
}
