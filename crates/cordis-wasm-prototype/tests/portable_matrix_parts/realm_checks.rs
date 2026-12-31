use super::*;

pub(crate) fn verify_service_realms(
    matrix: &ServiceMatrix,
    root: &Context,
    catalog: &PreparedTargetCatalog,
    outcome: &LoadOutcome,
    facade_provider: &FiberHandle,
) {
    let snapshot = root.runtime_snapshot();
    let contract = GeneratedEcho::contract();
    let name = GeneratedEcho::service_name();
    let mut realms = Vec::new();
    let mut occurrences = std::collections::HashSet::new();
    for cell in &matrix.0 {
        let EntryOutcome::Spawned {
            fiber_handle,
            resolve_key,
            ..
        } = outcome.entry(&cell.provider_id).unwrap()
        else {
            panic!("missing planned Service provider");
        };
        let binding = catalog.binding(resolve_key).unwrap();
        assert_eq!(
            binding.identity().executor_id(),
            target_identity(resolve_key, cell.provider).executor_id(),
        );
        let provider = cell.provider_target.lock().clone().unwrap();
        let consumer = cell.consumer_target.lock().clone().unwrap();
        let publication = snapshot
            .services()
            .iter()
            .find(|slot| {
                slot.visible()
                    && slot.service() == name.as_str()
                    && slot.provider() == &fiber_handle.id()
            })
            .unwrap();
        assert_eq!(publication.id(), &portable_occurrence(&provider));
        assert!(
            !realms.contains(publication.realm()) && occurrences.insert(publication.id().clone())
        );
        realms.push(publication.realm().clone());
        let context = cordis_core::__internal::capture_foreign_context(&consumer.context).unwrap();
        assert!(context.try_portable(&name, &contract).is_ok());
        if cell.provider == Language::Rust && cell.consumer == Language::Rust {
            assert_eq!(cell.provider_calls.load(Ordering::SeqCst), 0);
            let isolated = consumer.context.with_isolated_service(name.as_str());
            let isolated = cordis_core::__internal::capture_foreign_context(&isolated).unwrap();
            assert_eq!(
                isolated.enter().unwrap().fiber_projection().fiber_id(),
                context.enter().unwrap().fiber_projection().fiber_id(),
            );
            assert!(matches!(
                isolated.try_portable(&name, &contract),
                Err(PortableServiceError::Unavailable { service }) if service == name
            ));
            assert_eq!(cell.provider_calls.load(Ordering::SeqCst), 0);
            assert!(matches!(
                consumer.context.try_native::<WrongEcho>(),
                Err(PortableServiceError::ContractMismatch { service }) if service == name
            ));
            assert_eq!(cell.provider_calls.load(Ordering::SeqCst), 0);
        }
    }
    let facade = snapshot
        .services()
        .iter()
        .find(|slot| {
            slot.visible()
                && slot.service() == name.as_str()
                && slot.provider() == &facade_provider.id()
        })
        .expect("unchanged JS provider must publish one explicit portable facade");
    assert!(!occurrences.contains(facade.id()));
    assert!(!realms.contains(facade.realm()));
}
