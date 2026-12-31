//! Forward and invariant tests for C4 generation-validated Scope and ServiceRealm
//! derivation on `ForeignContextCapability`.


use crate::harness::{self, cordis_test};

use cordis_core::__internal::{
    ForeignContextCapability, StaleForeignGeneration, capture_foreign_context,
};
use cordis_core::event::{Event, QueryOutcome, Routing, responder_sync};
use cordis_core::service::{RealmMappingError, ServiceLookupError, ServiceName};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin, Service};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::sync::Arc;

struct CacheSvc(&'static str);
impl Service for CacheSvc {
    const NAME: &'static str = "c4.cache";
}

struct DbSvc(&'static str);
impl Service for DbSvc {
    const NAME: &'static str = "c4.db";
}

struct PingEvent;
impl Event for PingEvent {
    const NAME: &'static str = "c4.ping";
    type Args = ();
    type Output = &'static str;
}

struct CapturePlugin(Arc<Mutex<Vec<ForeignContextCapability>>>);
impl Plugin for CapturePlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
        let cap = capture_foreign_context(&ctx).expect("live generation captures cleanly");
        self.0.lock().push(cap);
        Ok(())
    }
}

#[test]
fn service_realm_allocation_isolation_and_atomic_batch_mapping_invariants() {
    let root = Context::new();
    let other_rt = Context::new();
    let cap = capture_foreign_context(&root).unwrap();

    // Default realm publications.
    let _default_cache = cap
        .provide_typed(Arc::new(CacheSvc("default")))
        .unwrap()
        .unwrap();
    let _default_db = cap
        .provide_typed(Arc::new(DbSvc("default-db")))
        .unwrap()
        .unwrap();

    // 1. with_isolated_service isolates only the named service.
    let isolated_cache = cap
        .enter()
        .unwrap()
        .with_isolated_service(ServiceName::new(CacheSvc::NAME));
    assert!(matches!(
        isolated_cache.try_typed_service::<CacheSvc>().unwrap(),
        Err(ServiceLookupError::Unavailable { .. })
    ));
    assert_eq!(
        isolated_cache
            .try_typed_service::<DbSvc>()
            .unwrap()
            .unwrap()
            .0,
        "default-db"
    );
    let _priv_cache = isolated_cache
        .provide_typed(Arc::new(CacheSvc("isolated")))
        .unwrap()
        .unwrap();
    assert_eq!(
        isolated_cache
            .try_typed_service::<CacheSvc>()
            .unwrap()
            .unwrap()
            .0,
        "isolated"
    );
    assert_eq!(
        cap.try_typed_service::<CacheSvc>().unwrap().unwrap().0,
        "default"
    );

    // 2. new_service_realm allocates distinct realms; with_service_realms joins exact slots.
    let r1 = cap.enter().unwrap().new_service_realm();
    let r2 = cap.enter().unwrap().new_service_realm();
    assert_ne!(r1, r2);

    let mapped_a = cap
        .enter()
        .unwrap()
        .with_service_realms(vec![
            (ServiceName::new(CacheSvc::NAME), r1.clone()),
            (ServiceName::new(DbSvc::NAME), r2.clone()),
        ])
        .unwrap();
    let mapped_b = cap
        .enter()
        .unwrap()
        .with_service_realms(vec![
            (ServiceName::new(CacheSvc::NAME), r1.clone()),
            (ServiceName::new(DbSvc::NAME), r2.clone()),
        ])
        .unwrap();
    let _r1_cache = mapped_a
        .provide_typed(Arc::new(CacheSvc("shared-r1")))
        .unwrap()
        .unwrap();
    assert_eq!(
        mapped_b.try_typed_service::<CacheSvc>().unwrap().unwrap().0,
        "shared-r1"
    );

    // 3. Duplicate service names are rejected BEFORE foreign-Runtime realm checks.
    let foreign_realm = other_rt.new_service_realm();
    let dup_err = cap
        .enter()
        .unwrap()
        .with_service_realms(vec![
            (ServiceName::new(CacheSvc::NAME), r1.clone()),
            (ServiceName::new(CacheSvc::NAME), foreign_realm.clone()),
        ])
        .err()
        .expect("duplicate service name must fail");
    assert_eq!(
        dup_err,
        RealmMappingError::DuplicateService {
            service: CacheSvc::NAME.to_owned()
        }
    );

    // 4. Foreign-Runtime realm is rejected cleanly.
    let foreign_err = cap
        .enter()
        .unwrap()
        .with_service_realms(vec![(ServiceName::new(CacheSvc::NAME), foreign_realm)])
        .err()
        .expect("foreign realm must fail");
    assert_eq!(
        foreign_err,
        RealmMappingError::ForeignRealm {
            service: CacheSvc::NAME.to_owned()
        }
    );
}

cordis_test! {
    async fn scope_and_child_scope_derivation_preserve_isolation_and_routing_hierarchy() {
        let root = Context::new();
        let cap = capture_foreign_context(&root).unwrap();

        let child_a = cap.enter().unwrap().with_child_scope();
        let child_b = cap.enter().unwrap().with_child_scope();

        let _reg_a = child_a
            .enter()
            .unwrap()
            .on::<PingEvent, _>(responder_sync(|_, ()| Ok::<_, Infallible>(Some("from-a"))))
            .unwrap();

        let scope_a = child_a.enter().unwrap().scope();
        let scope_b = child_b.enter().unwrap().scope();

        // Querying child_a's scope reaches child_a's listener.
        let outcome_a = child_a
            .enter()
            .unwrap()
            .query::<PingEvent>(Routing::Scoped(scope_a), ())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome_a, QueryOutcome::Answer("from-a"));

        // Sibling scope_b does NOT reach child_a's listener.
        let outcome_b = child_b
            .enter()
            .unwrap()
            .query::<PingEvent>(Routing::Scoped(scope_b), ())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome_b, QueryOutcome::Miss);

        // Grandchild derived from child_a reaches child_a's listener.
        let grandchild_a = child_a.enter().unwrap().with_child_scope();
        let gc_scope = grandchild_a.enter().unwrap().scope();
        let outcome_gc = grandchild_a
            .enter()
            .unwrap()
            .query::<PingEvent>(Routing::Scoped(gc_scope), ())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome_gc, QueryOutcome::Answer("from-a"));
    }
}

cordis_test! {
    async fn derived_capabilities_preserve_exact_generation_and_fail_after_restart_and_dispose() {
        let root = Context::new();
        let captures = Arc::new(Mutex::new(Vec::new()));
        let fiber = root
            .spawn(PreparedPlugin::from_input(
                CapturePlugin(captures.clone()),
                (),
            ))
            .await
            .unwrap();
        assert_eq!(fiber.state(), FiberState::Active);

        let gen1 = captures.lock()[0].clone();
        let realm = gen1.enter().unwrap().new_service_realm();
        let gen1_isolated = gen1
            .enter()
            .unwrap()
            .with_isolated_service(ServiceName::new(CacheSvc::NAME));
        let gen1_mapped = gen1
            .enter()
            .unwrap()
            .with_service_realms(vec![(ServiceName::new(DbSvc::NAME), realm.clone())])
            .unwrap();
        let gen1_child_scope = gen1.enter().unwrap().with_child_scope();

        // Restart the fiber -> gen1 is retired, gen2 is opened on the SAME Fiber.
        fiber.restart().await.unwrap();
        assert_eq!(fiber.ready().await.unwrap(), FiberState::Active);
        let gen2 = captures.lock()[1].clone();

        // Every capability derived from gen1 MUST have preserved gen1 directly (never
        // re-capturing the restarted fiber's gen2) and MUST reject every operation.
        for stale in [&gen1, &gen1_isolated, &gen1_mapped, &gen1_child_scope] {
            assert_eq!(stale.validate(), Err(StaleForeignGeneration));
            assert!(matches!(stale.enter(), Err(StaleForeignGeneration)));
            assert!(matches!(
                stale.provide_typed(Arc::new(CacheSvc("stale"))),
                Err(StaleForeignGeneration)
            ));
        }

        // Meanwhile gen2 succeeds on all 5 derivation methods.
        let gen2_realm = gen2.enter().unwrap().new_service_realm();
        let gen2_isolated = gen2
            .enter()
            .unwrap()
            .with_isolated_service(ServiceName::new(CacheSvc::NAME));
        let gen2_mapped = gen2
            .enter()
            .unwrap()
            .with_service_realms(vec![(ServiceName::new(DbSvc::NAME), gen2_realm)])
            .unwrap();
        let _gen2_scope = gen2.enter().unwrap().scope();
        let gen2_child = gen2.enter().unwrap().with_child_scope();
        assert!(gen2_isolated.validate().is_ok());
        assert!(gen2_mapped.validate().is_ok());
        assert!(gen2_child.validate().is_ok());

        // Dispose the fiber -> gen2 and its derived capabilities become stale too.
        fiber.dispose().await.unwrap();
        for disposed in [&gen2, &gen2_isolated, &gen2_mapped, &gen2_child] {
            assert_eq!(disposed.validate(), Err(StaleForeignGeneration));
            assert!(matches!(disposed.enter(), Err(StaleForeignGeneration)));
        }
    }
}
