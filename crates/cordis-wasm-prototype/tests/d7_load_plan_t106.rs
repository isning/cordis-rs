//! D7 interoperability acceptance for issue 106.

#[path = "support/d7_plain_events.rs"]
mod d7_plain_events;

// The standalone suites also compile these fixture builders and assertions.
#[allow(dead_code)]
mod portable_event_matrix_t106;
#[allow(dead_code)]
mod portable_matrix_t106;
#[allow(dead_code, unused_imports)]
mod portable_wasm;

use std::time::Duration;

use cordis_core::{Context, FiberState};
use cordis_loader::LoadPlanBuilder;
use cordis_loader::package_catalog::PreparedTargetCatalogBuilder;
use d7_plain_events::register_plain_event_matrix;
use portable_event_matrix_t106::{
    register_around_matrix, register_query_matrix, verify_around_matrix,
    verify_event_store_drained, verify_query_matrix,
};
use portable_matrix_t106::{
    register_service_matrix, restart_at_service_checkpoints, verify_service_matrix,
    verify_service_realms,
};
use portable_wasm::{
    arm_capability_shutdown, register_capability_matrix, verify_capability_matrix,
    verify_capability_shutdown,
};

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    tokio::time::timeout(Duration::from_secs(360), async {
        let root = Context::new();
        let mut catalog = PreparedTargetCatalogBuilder::new();
        let mut plan = LoadPlanBuilder::new();
        let capabilities = register_capability_matrix(&mut catalog, &mut plan);
        let services = register_service_matrix(&mut catalog, &mut plan);
        let query = register_query_matrix(&mut catalog, &mut plan);
        let around = register_around_matrix(&mut catalog, &mut plan);
        let plain = register_plain_event_matrix(&mut catalog, &mut plan);
        let catalog = catalog.finish();
        let plan = plan.finish().unwrap();
        assert_eq!(catalog.bindings().len(), 187);

        let (outcome, ()) = tokio::join!(
            plan.load(&root, &catalog),
            restart_at_service_checkpoints(&services),
        );
        assert_eq!(outcome.entries().len(), catalog.bindings().len() + 1);
        assert_eq!(
            outcome.fiber_handles().count(),
            184,
            "unexpected failure in catalog {}: {:?}",
            catalog.fingerprint().to_hex(),
            outcome
                .entries()
                .iter()
                .filter(|entry| matches!(
                    entry,
                    cordis_loader::outcome::EntryOutcome::Failed { .. }
                ))
                .collect::<Vec<_>>(),
        );
        assert_eq!(plain.len(), 18);
        for id in plain {
            let cordis_loader::outcome::EntryOutcome::Spawned { fiber_handle, .. } =
                outcome.entry(&id).unwrap()
            else {
                panic!("plain Event probe failed: {:?}", outcome.entry(&id));
            };
            assert_eq!(fiber_handle.state(), FiberState::Active);
        }
        let (realms, occurrences) = verify_service_realms(&services, &root, &catalog, &outcome);
        let facade_provider = query.facade_provider(&outcome);
        let snapshot = root.runtime_snapshot();
        let facade = snapshot
            .services()
            .iter()
            .find(|slot| {
                slot.visible()
                    && slot.service() == "cordis.fixture.portable.echo"
                    && slot.provider() == &facade_provider.id()
            })
            .expect("unchanged JS provider must publish one explicit portable facade");
        assert!(!occurrences.contains(facade.id()));
        assert!(!realms.contains(facade.realm()));
        let (receipts, rollback_owners) =
            verify_capability_matrix(&capabilities, &outcome, &root).await;
        verify_query_matrix(query, &root, &outcome).await;
        verify_around_matrix(around, &root, &outcome).await;
        verify_service_matrix(services, &outcome).await;

        let pending_send = arm_capability_shutdown(&capabilities, &catalog, &outcome).await;
        let members = outcome
            .entries()
            .iter()
            .filter_map(|entry| {
                let cordis_loader::outcome::EntryOutcome::Spawned {
                    id, fiber_handle, ..
                } = entry
                else {
                    return None;
                };
                Some((
                    id.clone(),
                    fiber_handle.id(),
                    fiber_handle.state(),
                    fiber_handle.harness_identity(),
                ))
            })
            .collect::<Vec<_>>();
        let shutdown = outcome.shutdown().await;
        pending_send.verify(&shutdown, &root).await;
        let mut domains = std::collections::HashSet::new();
        for (entry, fiber, state, (generation, domain)) in members {
            let member = shutdown
                .members
                .iter()
                .find(|member| member.entry == entry)
                .unwrap();
            assert_eq!(member.fiber, fiber);
            assert_eq!(member.generation, generation.into());
            let claim = if state == FiberState::Disposed {
                cordis_loader::ShutdownClaim::Joined
            } else {
                cordis_loader::ShutdownClaim::Won
            };
            assert_eq!(member.claim, claim, "entry {entry:?} was {state:?}");
            domains.extend(domain.map(cordis_loader::ShutdownDomainIdentity::from));
        }
        assert_eq!(shutdown.domains.len(), domains.len());
        for domain in &shutdown.domains {
            assert!(domains.remove(&domain.identity));
            assert_eq!(
                domain.outcome,
                cordis_loader::ShutdownDomainOutcome::Shutdown
            );
        }
        assert_eq!(shutdown.members.len(), 184);
        for member in &shutdown.members {
            assert_eq!(member.final_state, FiberState::Disposed, "{member:?}");
            assert!(member.cleanup.is_empty(), "{member:?}");
        }
        verify_capability_shutdown(capabilities, receipts, rollback_owners, &shutdown, &root).await;
        assert!(root.runtime_snapshot().services().is_empty());
        verify_event_store_drained(&root).await;
        println!(
            "D7 LoadPlan passed for catalog {}",
            catalog.fingerprint().to_hex()
        );
    })
    .await
    .expect("the shared D7 graph must converge and drain before the deadline");
}
