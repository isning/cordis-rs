//! Executor-local dynamic Service occurrence conformance.

#![cfg(feature = "internal-api")]

use cordis_core::__internal::{ForeignContextCapability, capture_foreign_context};
use cordis_core::service::{
    ExecutorLocalContract, ExecutorLocalLookupError, ExecutorLocalPublishError,
    ExecutorLocalServiceRef, ExecutorLocalValue, ExecutorLocalValueError, ServiceName,
};
use cordis_core::{Context, FiberState, InjectSpec, Plugin, PreparedPlugin, Service};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn contract(local: &str) -> ExecutorLocalContract {
    ExecutorLocalContract::new("deno-v8", "cordis-js-4rc13-exact", local)
}

struct NativeSameName;

impl Service for NativeSameName {
    const NAME: &'static str = "same-contract-table";
}

struct DynamicConsumer {
    name: ServiceName,
    contract: ExecutorLocalContract,
    applies: Arc<AtomicUsize>,
}

struct DynamicProvider {
    name: ServiceName,
    contract: ExecutorLocalContract,
    values: Arc<Mutex<Vec<ExecutorLocalValue>>>,
    capabilities: Arc<Mutex<Vec<ForeignContextCapability>>>,
}

impl Plugin for DynamicProvider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = ExecutorLocalPublishError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply(
        &self,
        context: Context,
        (): &(),
    ) -> impl Future<Output = Result<(), ExecutorLocalPublishError>> + Send {
        let name = self.name.clone();
        let contract = self.contract.clone();
        let values = self.values.clone();
        let capabilities = self.capabilities.clone();
        async move {
            let foreign = capture_foreign_context(&context)
                .expect("apply receives the currently open generation");
            let value = foreign
                .bind_executor_local_value(contract.clone())
                .expect("the apply generation binds its own opaque value");
            let _publication = foreign.provide_executor_local(name, contract, value.clone())?;
            values.lock().push(value);
            capabilities.lock().push(foreign);
            Ok(())
        }
    }
}

struct CapturingConsumer {
    name: ServiceName,
    contract: ExecutorLocalContract,
    references: Arc<Mutex<Vec<ExecutorLocalServiceRef>>>,
}

impl Plugin for CapturingConsumer {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = ExecutorLocalLookupError;

    fn inject(&self) -> InjectSpec {
        cordis_core::__internal::require_executor_local(
            InjectSpec::none(),
            self.name.clone(),
            self.contract.clone(),
        )
    }

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply(
        &self,
        context: Context,
        (): &(),
    ) -> impl Future<Output = Result<(), ExecutorLocalLookupError>> + Send {
        let name = self.name.clone();
        let contract = self.contract.clone();
        let references = self.references.clone();
        async move {
            let reference = capture_foreign_context(&context)
                .map_err(|_| ExecutorLocalLookupError::StaleGeneration)?
                .try_executor_local(&name, &contract)?;
            references.lock().push(reference);
            Ok(())
        }
    }
}

impl Plugin for DynamicConsumer {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn inject(&self) -> InjectSpec {
        cordis_core::__internal::require_executor_local(
            InjectSpec::none(),
            self.name.clone(),
            self.contract.clone(),
        )
    }

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply(
        &self,
        context: Context,
        (): &(),
    ) -> impl Future<Output = Result<(), Infallible>> + Send {
        let name = self.name.clone();
        let contract = self.contract.clone();
        let applies = self.applies.clone();
        async move {
            capture_foreign_context(&context)
                .unwrap()
                .try_executor_local(&name, &contract)
                .expect("exact declared dependency is visible");
            applies.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }
}

#[test]
fn runtime_name_publication_is_occurrence_bound_and_withdraws_exactly() {
    let context = Context::new();
    let foreign = capture_foreign_context(&context).expect("root generation is open");
    let name = ServiceName::new(format!("dynamic-{}", 41 + 1));
    let contract = contract("cordis-js-dynamic");
    let value = foreign.bind_executor_local_value(contract.clone()).unwrap();

    let publication = foreign
        .provide_executor_local(name.clone(), contract.clone(), value.clone())
        .expect("first exact publication is admitted");
    assert!(matches!(
        foreign.provide_executor_local(
            name.clone(),
            contract.clone(),
            foreign
                .bind_executor_local_value(contract.clone())
                .unwrap(),
        ),
        Err(ExecutorLocalPublishError::DuplicatePublication { service })
            if service == name
    ));
    let reference = foreign
        .try_executor_local(&name, &contract)
        .expect("the exact occurrence is visible");

    assert_eq!(reference.value(), Ok(value));
    publication.remove().expect("exact withdrawal succeeds");
    assert_eq!(
        reference.value(),
        Err(ExecutorLocalLookupError::StaleOccurrence {
            service: name.clone(),
        })
    );
    assert!(matches!(
        foreign.try_executor_local(&name, &contract),
        Err(ExecutorLocalLookupError::Unavailable { service }) if service == name
    ));
}

#[test]
fn executor_local_set_keeps_the_current_occurrence_and_returns_the_old_value() {
    let context = Context::new();
    let foreign = capture_foreign_context(&context).unwrap();
    let name = ServiceName::new("dynamic-set");
    let contract = contract("dynamic-set");
    let first = foreign.bind_executor_local_value(contract.clone()).unwrap();
    let _publication = foreign
        .provide_executor_local(name.clone(), contract.clone(), first.clone())
        .unwrap();
    let reference = foreign.try_executor_local(&name, &contract).unwrap();
    let second = foreign.bind_executor_local_value(contract.clone()).unwrap();

    assert_eq!(
        foreign
            .set_executor_local(name, contract, second.clone())
            .unwrap(),
        first
    );
    assert_eq!(reference.value(), Ok(second));
}

#[test]
fn isolate_realm_and_runtime_lifetime_contract_binding_are_exact() {
    let root = Context::new();
    let name = ServiceName::new(String::from("runtime-value"));
    let realm_a = root.new_service_realm();
    let realm_b = root.new_service_realm();
    let context_a = root
        .with_service_realms([(name.as_str(), realm_a)])
        .expect("realm belongs to this runtime");
    let context_b = root
        .with_service_realms([(name.as_str(), realm_b)])
        .expect("realm belongs to this runtime");
    let foreign_a = capture_foreign_context(&context_a).unwrap();
    let foreign_b = capture_foreign_context(&context_b).unwrap();
    let foreign_root = capture_foreign_context(&root).unwrap();
    let exact = contract("exact");
    let other = contract("other");
    let value_a = foreign_a.bind_executor_local_value(exact.clone()).unwrap();
    let value_b = foreign_b.bind_executor_local_value(exact.clone()).unwrap();

    let publication_a = foreign_a
        .provide_executor_local(name.clone(), exact.clone(), value_a.clone())
        .unwrap();
    let publication_b = foreign_b
        .provide_executor_local(name.clone(), exact.clone(), value_b.clone())
        .unwrap();

    assert_eq!(
        foreign_a.try_executor_local(&name, &exact).unwrap().value(),
        Ok(value_a)
    );
    assert_eq!(
        foreign_b.try_executor_local(&name, &exact).unwrap().value(),
        Ok(value_b)
    );
    assert!(matches!(
        foreign_root.try_executor_local(&name, &exact),
        Err(ExecutorLocalLookupError::Unavailable { service }) if service == name
    ));
    assert!(matches!(
        foreign_a.try_executor_local(&name, &other),
        Err(ExecutorLocalLookupError::ContractMismatch { service }) if service == name
    ));

    publication_a.remove().unwrap();
    publication_b.remove().unwrap();
    assert!(matches!(
        foreign_a.provide_executor_local(
            name.clone(),
            other.clone(),
            foreign_a.bind_executor_local_value(other).unwrap(),
        ),
        Err(cordis_core::service::ExecutorLocalPublishError::ContractMismatch { service })
            if service == name
    ));
}

harness::cordis_test! {
async fn exact_dynamic_dependency_converges_on_new_occurrences_without_rebinding_old_refs() {
    let root = Context::new();
    let foreign = capture_foreign_context(&root).unwrap();
    let name = ServiceName::new("dynamic-dependency");
    let contract = contract("dependency");
    let applies = Arc::new(AtomicUsize::new(0));
    let consumer = root
        .spawn(PreparedPlugin::from_input(
            DynamicConsumer {
                name: name.clone(),
                contract: contract.clone(),
                applies: applies.clone(),
            },
            (),
        ))
        .await
        .unwrap();

    assert_eq!(consumer.state(), FiberState::Pending);
    let first_value = foreign.bind_executor_local_value(contract.clone()).unwrap();
    let first_publication = foreign
        .provide_executor_local(name.clone(), contract.clone(), first_value.clone())
        .unwrap();
    assert_eq!(consumer.ready().await.unwrap(), FiberState::Active);
    assert_eq!(applies.load(Ordering::SeqCst), 1);
    let old_reference = foreign.try_executor_local(&name, &contract).unwrap();

    first_publication.remove().unwrap();
    assert_eq!(consumer.ready().await.unwrap(), FiberState::Pending);
    let second_value = foreign.bind_executor_local_value(contract.clone()).unwrap();
    let _second_publication = foreign
        .provide_executor_local(name.clone(), contract.clone(), second_value.clone())
        .unwrap();
    assert_eq!(consumer.ready().await.unwrap(), FiberState::Active);
    assert_eq!(applies.load(Ordering::SeqCst), 2);
    assert_eq!(
        old_reference.value(),
        Err(ExecutorLocalLookupError::StaleOccurrence {
            service: name.clone(),
        })
    );
    assert_eq!(
        foreign
            .try_executor_local(&name, &contract)
            .unwrap()
            .value(),
        Ok(second_value)
    );
    consumer.dispose().await.unwrap();
}

async fn provider_and_consumer_generation_teardown_revoke_exact_handles_without_leaks() {
    let root = Context::new();
    let foreign_root = capture_foreign_context(&root).unwrap();
    let name = ServiceName::new("generation-owned");
    let contract = contract("generation-owned");
    let values = Arc::new(Mutex::new(Vec::new()));
    let capabilities = Arc::new(Mutex::new(Vec::new()));
    let provider = root
        .spawn(PreparedPlugin::from_input(
            DynamicProvider {
                name: name.clone(),
                contract: contract.clone(),
                values: values.clone(),
                capabilities: capabilities.clone(),
            },
            (),
        ))
        .await
        .unwrap();
    let first_provider_ref = foreign_root.try_executor_local(&name, &contract).unwrap();
    let first_value = values.lock()[0].clone();
    let replay_name = ServiceName::new("generation-owned-replay");
    assert_eq!(first_value.validate(), Ok(()));
    assert!(matches!(
        foreign_root.provide_executor_local(
            replay_name.clone(),
            contract.clone(),
            first_value.clone(),
        ),
        Err(ExecutorLocalPublishError::ValueGenerationMismatch { service })
            if service == replay_name
    ));

    provider.restart().await.unwrap();
    assert_eq!(
        first_value.validate(),
        Err(ExecutorLocalValueError::StaleGeneration)
    );
    let current_capability = capabilities.lock()[1].clone();
    assert!(matches!(
        current_capability.provide_executor_local(
            replay_name.clone(),
            contract.clone(),
            first_value.clone(),
        ),
        Err(ExecutorLocalPublishError::StaleValue { service }) if service == replay_name
    ));
    let rebound = current_capability
        .rebind_executor_local_value(&first_value)
        .expect("rebinding is an explicit new-generation wrapper operation");
    assert_eq!(rebound, first_value, "rebinding preserves local identity");
    assert_eq!(rebound.validate(), Ok(()));
    current_capability
        .provide_executor_local(replay_name, contract.clone(), rebound)
        .expect("the explicitly rebound wrapper belongs to the new generation")
        .remove()
        .unwrap();
    assert!(matches!(
        first_provider_ref.value(),
        Err(ExecutorLocalLookupError::StaleOccurrence { service }) if service == name
    ));
    let second_provider_ref = foreign_root.try_executor_local(&name, &contract).unwrap();
    assert_eq!(values.lock().len(), 2);

    let references = Arc::new(Mutex::new(Vec::new()));
    let consumer = root
        .spawn(PreparedPlugin::from_input(
            CapturingConsumer {
                name: name.clone(),
                contract: contract.clone(),
                references: references.clone(),
            },
            (),
        ))
        .await
        .unwrap();
    let first_consumer_ref = references.lock().remove(0);
    consumer.restart().await.unwrap();
    assert_eq!(
        first_consumer_ref.value(),
        Err(ExecutorLocalLookupError::StaleGeneration)
    );
    let second_consumer_ref = references.lock().remove(0);
    assert!(second_consumer_ref.value().is_ok());
    consumer.dispose().await.unwrap();
    assert_eq!(
        second_consumer_ref.value(),
        Err(ExecutorLocalLookupError::StaleGeneration)
    );

    provider.dispose().await.unwrap();
    assert!(matches!(
        second_provider_ref.value(),
        Err(ExecutorLocalLookupError::StaleOccurrence { service }) if service == name
    ));
    assert!(root.runtime_snapshot().services().is_empty());
}

async fn exact_dynamic_dependency_reports_contract_mismatch_instead_of_missing() {
    let root = Context::new();
    let foreign = capture_foreign_context(&root).unwrap();
    let name = ServiceName::new("mismatched-dynamic-dependency");
    let provided = contract("provided");
    let required = contract("required");
    let value = foreign.bind_executor_local_value(provided.clone()).unwrap();
    let _publication = foreign
        .provide_executor_local(name.clone(), provided, value)
        .unwrap();
    let consumer = root
        .spawn(PreparedPlugin::from_input(
            DynamicConsumer {
                name: name.clone(),
                contract: required.clone(),
                applies: Arc::new(AtomicUsize::new(0)),
            },
            (),
        ))
        .await
        .unwrap();

    assert_eq!(consumer.state(), FiberState::Pending);
    assert!(
        consumer.pending_missing().is_empty(),
        "a bound incompatible contract is not a missing provider"
    );
    assert_eq!(
        cordis_core::__internal::pending_dependency_diagnostics(&consumer),
        [
            cordis_core::__internal::DependencyDiagnosis::ContractMismatch {
                service: name,
                expected: required,
            }
        ]
    );
    consumer.dispose().await.unwrap();
}
}

#[test]
fn native_and_executor_local_contracts_share_one_runtime_binding_table() {
    let native_first = Context::new();
    let dynamic_name = ServiceName::new(NativeSameName::NAME);
    let dynamic_contract = contract("same-name");
    let _native_publication = native_first.provide(Arc::new(NativeSameName)).unwrap();
    let foreign = capture_foreign_context(&native_first).unwrap();
    assert!(matches!(
        foreign.provide_executor_local(
            dynamic_name.clone(),
            dynamic_contract.clone(),
            foreign
                .bind_executor_local_value(dynamic_contract.clone())
                .unwrap(),
        ),
        Err(ExecutorLocalPublishError::ContractMismatch { service })
            if service == dynamic_name
    ));

    let dynamic_first = Context::new();
    let foreign = capture_foreign_context(&dynamic_first).unwrap();
    let dynamic_value = foreign
        .bind_executor_local_value(dynamic_contract.clone())
        .unwrap();
    let _dynamic_publication = foreign
        .provide_executor_local(dynamic_name, dynamic_contract, dynamic_value)
        .unwrap();
    assert!(matches!(
        dynamic_first.try_service::<NativeSameName>(),
        Err(cordis_core::service::ServiceLookupError::ContractMismatch {
            service: NativeSameName::NAME,
        })
    ));
}

harness::cordis_test! {
async fn t111_retained_host_publication_refuses_replaced_and_disposed_generation() {
    let root = Context::new();
    let capabilities = Arc::new(Mutex::new(Vec::new()));
    let name = ServiceName::new("t111-host");
    let contract = contract("t111-host");
    let plugin = DynamicProvider {
        name: name.clone(),
        contract: contract.clone(),
        values: Arc::new(Mutex::new(Vec::new())),
        capabilities: capabilities.clone(),
    };
    let provider = root
        .spawn(PreparedPlugin::from_input(plugin, ()))
        .await
        .unwrap();
    for dispose in [false, true] {
        let host = capabilities.lock().last().unwrap().clone();
        let value = host.bind_executor_local_value(contract.clone()).unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        let attempted = tokio::spawn({
            let name = name.clone();
            let contract = contract.clone();
            async move {
                host.validate().unwrap();
                ready_tx.send(()).unwrap();
                resume_rx.await.unwrap();
                assert!(host.validate().is_err());
                assert!(matches!(
                    host.provide_executor_local(name, contract, value),
                    Err(ExecutorLocalPublishError::StaleGeneration)
                ));
            }
        });
        ready_rx.await.unwrap();
        if dispose {
            provider.dispose().await.unwrap();
        } else {
            provider.restart().await.unwrap();
        }
        resume_tx.send(()).unwrap();
        attempted.await.unwrap();
        if !dispose {
            let fresh = capabilities.lock().last().unwrap().clone();
            fresh.validate().unwrap();
            fresh
                .try_executor_local(&name, &contract)
                .unwrap()
                .value()
                .unwrap();
        }
    }
    let snapshot = root.runtime_snapshot();
    assert_eq!(snapshot.fibers().len(), 1);
    assert!(snapshot.services().is_empty());
}
}

#[path = "../../../tests/support/harness.rs"]
mod harness;
use harness::cordis_test;

struct PublicationLifecycleCase {
    name: &'static str,
    replace_count: usize,
    explicit_remove_before_dispose: bool,
}

const PUBLICATION_LIFECYCLE_CASES: &[PublicationLifecycleCase] = &[
    PublicationLifecycleCase {
        name: "provide_then_single_in_place_set_then_explicit_remove",
        replace_count: 1,
        explicit_remove_before_dispose: true,
    },
    PublicationLifecycleCase {
        name: "provide_then_triple_in_place_set_preserves_occurrence_until_generation_dispose",
        replace_count: 3,
        explicit_remove_before_dispose: false,
    },
    PublicationLifecycleCase {
        name: "provide_without_set_then_explicit_remove",
        replace_count: 0,
        explicit_remove_before_dispose: true,
    },
];

cordis_test! {
    async fn publication_lifecycle_in_place_set_and_withdraw_table_holds() {
        let mut failures = Vec::new();
        for case in PUBLICATION_LIFECYCLE_CASES {
            let root = Context::new();
            let slot = Arc::new(Mutex::new(None));
            struct CapHolder(Arc<Mutex<Option<Context>>>);
            impl Plugin for CapHolder {
                type Config = ();
                type Input = ();
                type PrepareError = Infallible;
                type ApplyError = Infallible;
                fn prepare(&self, (): ()) -> Result<(), Infallible> {
                    Ok(())
                }
                async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
                    *self.0.lock() = Some(ctx);
                    Ok(())
                }
            }
            let provider = root
                .spawn(PreparedPlugin::from_input(CapHolder(slot.clone()), ()))
                .await
                .unwrap();
            let provider_ctx = slot.lock().take().unwrap();
            let provider_cap = capture_foreign_context(&provider_ctx).unwrap();
            let consumer_cap = capture_foreign_context(&root).unwrap();

            let svc_name = ServiceName::new("dynamic.lifecycle.table");
            let svc_contract = contract("lifecycle-v1");
            let mut current_val = provider_cap
                .bind_executor_local_value(svc_contract.clone())
                .unwrap();
            let publication = provider_cap
                .provide_executor_local(svc_name.clone(), svc_contract.clone(), current_val.clone())
                .unwrap();

            // Resolve reference once before any `set_executor_local` calls; in-place updates
            // must keep the exact same `ServiceOccurrenceId` valid on `retained_ref`!
            let retained_ref: ExecutorLocalServiceRef = consumer_cap
                .try_executor_local(&svc_name, &svc_contract)
                .unwrap();
            if retained_ref.value().as_ref() != Ok(&current_val) {
                failures.push(format!("{}: initial value mismatch", case.name));
            }

            for step in 0..case.replace_count {
                let next_val = provider_cap
                    .bind_executor_local_value(svc_contract.clone())
                    .unwrap();
                let previous = provider_cap
                    .set_executor_local(svc_name.clone(), svc_contract.clone(), next_val.clone())
                    .unwrap();
                if previous != current_val {
                    failures.push(format!("{}: step {step} previous value mismatch", case.name));
                }
                if retained_ref.value().as_ref() != Ok(&next_val) {
                    failures.push(format!(
                        "{}: step {step} retained_ref broke across in-place set",
                        case.name
                    ));
                }
                current_val = next_val;
            }

            if case.explicit_remove_before_dispose {
                publication.remove().unwrap();
                if !matches!(
                    retained_ref.value(),
                    Err(ExecutorLocalLookupError::StaleOccurrence { .. })
                ) {
                    failures.push(format!("{}: retained_ref still live after remove()", case.name));
                }
                provider.dispose().await.unwrap();
            } else {
                provider.dispose().await.unwrap();
                if !matches!(
                    retained_ref.value(),
                    Err(ExecutorLocalLookupError::StaleOccurrence { .. })
                ) {
                    failures.push(format!("{}: retained_ref still live after dispose()", case.name));
                }
                if publication.remove().is_ok() {
                    failures.push(format!(
                        "{}: remove() after generation disposal must fail closed",
                        case.name
                    ));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}
