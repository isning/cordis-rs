
fn target_identity(key: &str, language: Language) -> PreparedTargetIdentity {
    match language {
        Language::Rust => identity((key, "cordis-matrix-native"),
            Sha256Digest::of(include_bytes!("../../../../cordis-js-exact-prototype/fixtures/portable/generated_echo.rs")),
            "generated_echo.rs",
            Sha256Digest::of(b"generated-native-echo"),
            "rust-native",
            "cordis-portable@1",
            "generated-portable",
        ),
        Language::JavaScript => identity((key, "@cordis/exact-js-portable"),
            Sha256Digest::of(include_bytes!("../../../../cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs")),
            "generated-echo.mjs",
            Sha256Digest::of(include_bytes!("../../../../cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs")),
            "v8-actor",
            "cordis-js-v8@1",
            "generated-portable",
        ),
        Language::Wasm => identity((key, "@cordis/fixture-rust-component"),
            Sha256Digest::of(RUST_COMPONENT),
            "rust-guest.component.wasm",
            component_import_graph::digest(),
            &format!("wasmtime-component@{WASMTIME_VERSION}"),
            BASE_WORLD,
            "component-trusted-host",
        ),
    }
}

fn spawned(outcome: &LoadOutcome, id: &cordis_loader::EntryId) -> FiberHandle {
    match outcome.entry(id).unwrap() {
        EntryOutcome::Spawned { fiber_handle, .. } => fiber_handle.clone(),
        other => panic!("expected spawned matrix target: {other:?}"),
    }
}

fn matrix_config(cell: usize, role: &str, language: Language, key: &str) -> Value {
    let behavior = match (role, language) {
        ("provider", Language::Rust) => "matrix-native",
        ("provider", Language::JavaScript) => "matrix-js",
        ("provider", Language::Wasm) => "portable-provide",
        ("consumer", Language::Wasm) => "portable-consume",
        ("mismatch", Language::Wasm) => "portable-consume-mismatch",
        ("consumer", _) => "portable-consume",
        ("mismatch", _) => "portable-contract-mismatch",
        _ => unreachable!("matrix roles are closed"),
    };
    serde_json::json!({
        "schema": "cordis.portable.matrix.v1",
        "cell": cell,
        "role": role,
        "language": language.label(),
        "key": key,
        "behavior": behavior,
    })
}

fn validate_matrix_config(
    request: &PluginRequest<'_>,
    expected: &Value,
) -> Result<Value, TargetFailure> {
    if request.resolve_key() != expected["key"].as_str().unwrap() || request.config() != expected {
        return Err(TargetFailure::new(
            TargetPhase::OccurrenceConfig,
            format!(
                "matrix target `{}` requires its exact generated occurrence configuration",
                request.resolve_key()
            ),
        )
        .unwrap());
    }
    Ok(request.config().clone())
}

fn config_behavior(config: &Value) -> &str {
    config["behavior"]
        .as_str()
        .expect("validated matrix behavior is text")
}

fn portable_occurrence(target: &LoadedTarget) -> ServicePublicationId {
    target
        .context
        .runtime_snapshot()
        .services()
        .iter()
        .find(|service| {
            service.service() == GeneratedEcho::service_name().as_str()
                && *service.provider() == target.fiber.id()
                && service.visible()
        })
        .unwrap_or_else(|| {
            panic!(
                "missing portable occurrence for provider {:?}",
                target.fiber.id()
            )
        })
        .id()
        .clone()
}

async fn assert_real_target_rejects_corrupt_config(
    catalog: &PreparedTargetCatalog,
    key: &str,
    realm: &str,
    valid: &Value,
) {
    let mut plan = LoadPlanBuilder::new();
    let mut corrupt = valid.clone();
    corrupt["schema"] = Value::String("cordis.portable.matrix.corrupt".into());
    let id = add_entry(&mut plan, key, realm, realm, corrupt);
    let root = Context::new();
    let outcome = plan.finish().unwrap().load(&root, catalog).await;
    match outcome.entry(&id).unwrap() {
        EntryOutcome::Failed {
            failure: LoaderFailure::Resolver(failure),
            ..
        } => assert!(
            failure.diagnostic().contains("phase=occurrence-config"),
            "unexpected resolver failure: {failure}"
        ),
        other => panic!("real matrix target admitted corrupt configuration: {other:?}"),
    }
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

pub(crate) struct ServiceMatrix(Vec<CellGraph>);

pub(crate) fn register_service_matrix(
    catalog: &mut PreparedTargetCatalogBuilder,
    plan: &mut LoadPlanBuilder,
) -> ServiceMatrix {
    let mut cells = Vec::new();
    let mut ordinal = 0;

    for provider in Language::ALL {
        for consumer in Language::ALL {
            ordinal += 1;
            let realm = format!("matrix-cell-{ordinal}");
            let provider_key = format!("matrix/{ordinal}/provider");
            let consumer_key = format!("matrix/{ordinal}/consumer");
            let mismatch_key = format!("matrix/{ordinal}/mismatch");
            let provider_config = matrix_config(ordinal, "provider", provider, &provider_key);
            let consumer_config = matrix_config(ordinal, "consumer", consumer, &consumer_key);
            let mismatch_config = matrix_config(ordinal, "mismatch", consumer, &mismatch_key);
            let provider_target = Arc::new(Mutex::new(None));
            let consumer_target = Arc::new(Mutex::new(None));
            let mismatch_target = Arc::new(Mutex::new(None));
            let native_reference = Arc::new(Mutex::new(None));
            let provider_calls = Arc::new(AtomicUsize::new(0));
            let mut provider_js = None;
            let mut consumer_js = None;
            let mut provider_wasm = None;
            let mut consumer_wasm = None;
            let mut checkpoint = None;
            let pending_consumer = (ordinal == 1).then(|| Arc::new(Mutex::new(None)));

            match provider {
                Language::Rust => {
                    let target = Arc::clone(&provider_target);
                    let expected = provider_config.clone();
                    let pending = pending_consumer.clone();
                    let calls = Arc::clone(&provider_calls);
                    catalog
                        .add_ready(
                            target_identity(&provider_key, provider),
                            move |request: PluginRequest<'_>| {
                                let config = validate_matrix_config(&request, &expected)?;
                                Ok(PreparedPlugin::from_input(
                                    CapturedNative {
                                        inner: NativeProvider {
                                            calls: Arc::clone(&calls),
                                            label: config_behavior(&config).to_owned(),
                                            pending_consumer: pending.clone(),
                                        },
                                        target: Arc::clone(&target),
                                    },
                                    (),
                                ))
                            },
                        )
                        .unwrap();
                }
                Language::JavaScript => {
                    let domain =
                        V8CompatibilityDomainId::new(format!("matrix/{ordinal}/provider")).unwrap();
                    let executor = start_v8(domain.clone());
                    provider_js = Some(Arc::clone(&executor));
                    let target = Arc::clone(&provider_target);
                    let key = provider_key.clone();
                    let expected = provider_config.clone();
                    catalog
                        .add_ready(
                            target_identity(&provider_key, provider),
                            move |request: PluginRequest<'_>| {
                                let config = validate_matrix_config(&request, &expected)?;
                                Ok(captured_v8(
                                    Arc::clone(&executor),
                                    key.clone(),
                                    V8GuestConfig::portable_service_provider(
                                        domain.clone(),
                                        config_behavior(&config),
                                    ),
                                    Arc::clone(&target),
                                ))
                            },
                        )
                        .unwrap();
                }
                Language::Wasm => {
                    let executor = Arc::new(WasmExecutor::new().unwrap());
                    provider_wasm = Some(Arc::clone(&executor));
                    let target = Arc::clone(&provider_target);
                    let key = provider_key.clone();
                    let expected = provider_config.clone();
                    catalog
                        .add_ready(
                            target_identity(&provider_key, provider),
                            move |request: PluginRequest<'_>| {
                                let config = validate_matrix_config(&request, &expected)?;
                                Ok(captured_wasm(
                                    Arc::clone(&executor),
                                    key.clone(),
                                    config_behavior(&config).to_owned(),
                                    Arc::clone(&target),
                                ))
                            },
                        )
                        .unwrap();
                }
            }

            match consumer {
                Language::Rust => {
                    let target = Arc::clone(&consumer_target);
                    let reference = Arc::clone(&native_reference);
                    let expected = consumer_config.clone();
                    catalog
                        .add_ready(
                            target_identity(&consumer_key, consumer),
                            move |request: PluginRequest<'_>| {
                                let config = validate_matrix_config(&request, &expected)?;
                                assert_eq!(config_behavior(&config), "portable-consume");
                                Ok(PreparedPlugin::from_input(
                                    CapturedNative {
                                        inner: NativeConsumer {
                                            reference: Arc::clone(&reference),
                                        },
                                        target: Arc::clone(&target),
                                    },
                                    (),
                                ))
                            },
                        )
                        .unwrap();
                    let expected = mismatch_config.clone();
                    catalog
                        .add_ready(
                            target_identity(&mismatch_key, consumer),
                            move |request: PluginRequest<'_>| {
                                let config = validate_matrix_config(&request, &expected)?;
                                assert_eq!(config_behavior(&config), "portable-contract-mismatch");
                                Ok(PreparedPlugin::from_input(NativeMismatch, ()))
                            },
                        )
                        .unwrap();
                }
                Language::JavaScript => {
                    let domain =
                        V8CompatibilityDomainId::new(format!("matrix/{ordinal}/consumer")).unwrap();
                    let executor = start_v8(domain.clone());
                    consumer_js = Some(Arc::clone(&executor));
                    let (guest_config, barrier) =
                        V8GuestConfig::portable_service_consumer_checkpoint(domain.clone());
                    checkpoint = Some(barrier);
                    let target = Arc::clone(&consumer_target);
                    let key = consumer_key.clone();
                    let main_executor = Arc::clone(&executor);
                    let expected = consumer_config.clone();
                    catalog
                        .add_ready(
                            target_identity(&consumer_key, consumer),
                            move |request: PluginRequest<'_>| {
                                let config = validate_matrix_config(&request, &expected)?;
                                assert_eq!(config_behavior(&config), "portable-consume");
                                Ok(captured_v8(
                                    Arc::clone(&main_executor),
                                    key.clone(),
                                    guest_config.clone(),
                                    Arc::clone(&target),
                                ))
                            },
                        )
                        .unwrap();
                    let mismatch_executor = Arc::clone(&executor);
                    let expected = mismatch_config.clone();
                    catalog
                        .add_ready(
                            target_identity(&mismatch_key, consumer),
                            move |request: PluginRequest<'_>| {
                                let config = validate_matrix_config(&request, &expected)?;
                                assert_eq!(config_behavior(&config), "portable-contract-mismatch");
                                Ok(v8(
                                    &mismatch_executor,
                                    "matrix/js-mismatch",
                                    V8GuestConfig::portable_service_contract_mismatch(
                                        domain.clone(),
                                    ),
                                ))
                            },
                        )
                        .unwrap();
                }
                Language::Wasm => {
                    let executor = Arc::new(WasmExecutor::new().unwrap());
                    consumer_wasm = Some(Arc::clone(&executor));
                    let target = Arc::clone(&consumer_target);
                    let key = consumer_key.clone();
                    let main_executor = Arc::clone(&executor);
                    let expected = consumer_config.clone();
                    catalog
                        .add_ready(
                            target_identity(&consumer_key, consumer),
                            move |request: PluginRequest<'_>| {
                                let config = validate_matrix_config(&request, &expected)?;
                                Ok(captured_wasm(
                                    Arc::clone(&main_executor),
                                    key.clone(),
                                    config_behavior(&config).to_owned(),
                                    Arc::clone(&target),
                                ))
                            },
                        )
                        .unwrap();
                    let mismatch_executor = Arc::clone(&executor);
                    let mismatch_target_capture = Arc::clone(&mismatch_target);
                    let expected = mismatch_config.clone();
                    catalog
                        .add_ready(
                            target_identity(&mismatch_key, consumer),
                            move |request: PluginRequest<'_>| {
                                let config = validate_matrix_config(&request, &expected)?;
                                Ok(captured_wasm(
                                    Arc::clone(&mismatch_executor),
                                    "matrix/wasm-mismatch".into(),
                                    config_behavior(&config).to_owned(),
                                    Arc::clone(&mismatch_target_capture),
                                ))
                            },
                        )
                        .unwrap();
                }
            }

            let pending_id = pending_consumer.as_ref().map(|_| {
                let key = format!("matrix/{ordinal}/pending");
                let config = matrix_config(ordinal, "consumer", Language::Rust, &key);
                let expected = config.clone();
                catalog
                    .add_ready(
                        target_identity(&key, Language::Rust),
                        move |request: PluginRequest<'_>| {
                            validate_matrix_config(&request, &expected)?;
                            let [InjectEntry::Required(service)] = request.inject() else {
                                return Err(TargetFailure::new(
                                    TargetPhase::OccurrenceConfig,
                                    "pending probe requires one Service",
                                )
                                .unwrap());
                            };
                            assert_eq!(service, GeneratedEcho::service_name().as_str());
                            let target = NativeConsumer {
                                reference: Arc::new(Mutex::new(None)),
                            };
                            Ok(PreparedPlugin::from_input(target, ()).with_inject_overlay(
                                cordis_core::InjectSpec::none().require(service.clone()),
                            ))
                        },
                    )
                    .unwrap();
                let mut entry = matrix_entry(&key, &realm, &realm, config);
                entry.inject.push(InjectEntry::Required(
                    GeneratedEcho::service_name().as_str().into(),
                ));
                plan.add_plugin(None, entry).unwrap()
            });
            let provider_id = add_entry(plan, &provider_key, &realm, &realm, provider_config);
            let consumer_id = add_entry(plan, &consumer_key, &realm, &realm, consumer_config);
            let mismatch_output_realm = format!("{realm}/mismatch-output");
            let mismatch_id = add_entry(
                plan,
                &mismatch_key,
                &realm,
                &mismatch_output_realm,
                mismatch_config,
            );
            cells.push(CellGraph {
                provider,
                consumer,
                provider_target,
                consumer_target,
                mismatch_target,
                native_reference,
                provider_calls,
                provider_js,
                consumer_js,
                provider_wasm,
                consumer_wasm,
                checkpoint,
                pending_consumer,
                retained_occurrence: Arc::new(Mutex::new(None)),
                replacement_occurrence: Arc::new(Mutex::new(None)),
                pending_id,
                provider_id,
                consumer_id,
                mismatch_id,
            });
        }
    }

    ServiceMatrix(cells)
}

#[cfg(test)]
cordis_test! {
    timeout_ms = 60_000,
    async fn all_nine_cells_share_one_catalog_plan_runtime_and_semantic_assertion_set() {
    let _ = |c: &CellGraph| c.provider_calls.load(Ordering::Relaxed);
    let root = Context::new();
    let mut catalog = PreparedTargetCatalogBuilder::new();
    let mut plan = LoadPlanBuilder::new();
    let matrix = register_service_matrix(&mut catalog, &mut plan);
    let catalog = Arc::new(catalog.finish());
    assert_eq!(catalog.bindings().len(), 28);
    for (cell, language) in [
        (1, Language::Rust),
        (4, Language::JavaScript),
        (7, Language::Wasm),
    ] {
        let key = format!("matrix/{cell}/provider");
        assert_real_target_rejects_corrupt_config(
            &catalog,
            &key,
            &format!("matrix-cell-{cell}"),
            &matrix_config(cell, "provider", language, &key),
        )
        .await;
    }
    let load_root = root.clone();
    let load_catalog = Arc::clone(&catalog);
    let loading = tokio::spawn(async move {
        plan.finish()
            .unwrap()
            .load(&load_root, &*load_catalog)
            .await
    });
    restart_at_service_checkpoints(&matrix).await;
    let outcome = loading.await.unwrap();
    verify_service_matrix(matrix, &outcome).await;
    assert!(root.runtime_snapshot().services().is_empty());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

pub(crate) async fn restart_at_service_checkpoints(matrix: &ServiceMatrix) {
    let cells = &matrix.0;
    for cell in cells {
        if let Some(checkpoint) = &cell.checkpoint {
            checkpoint.wait_entered().await;
            let provider_target = cell.provider_target.lock().as_ref().unwrap().clone();
            let provider = provider_target.fiber.clone();
            let provider_generation =
                cordis_core::__internal::capture_foreign_context(&provider_target.context).unwrap();
            cell.retained_occurrence
                .lock()
                .replace(portable_occurrence(&provider_target));
            let restarting = tokio::spawn(async move { provider.restart().await });
            cordis_core::__internal::wait_foreign_generation_closing(&provider_generation).await;
            checkpoint.release();
            restarting.await.unwrap().unwrap();
            cell.replacement_occurrence
                .lock()
                .replace(portable_occurrence(
                    cell.provider_target.lock().as_ref().unwrap(),
                ));
        }
    }
}

#[path = "../../portable_matrix_parts/realm_checks.rs"]
pub(crate) mod realm_checks;
const _: fn(&ServiceMatrix, &Context, &PreparedTargetCatalog, &LoadOutcome, &FiberHandle) = realm_checks::verify_service_realms;


pub(crate) async fn verify_service_matrix(matrix: ServiceMatrix, outcome: &LoadOutcome) {
    let cells = matrix.0;
    let mut t100_cells = Vec::new();
    for cell in &cells {
        let provider = spawned(outcome, &cell.provider_id);
        let consumer = spawned(outcome, &cell.consumer_id);
        assert_eq!(provider.state(), FiberState::Active);
        if let Some(id) = &cell.pending_id {
            let fiber = spawned(outcome, id);
            fiber
                .wait_state(FiberState::Active, std::time::Duration::from_secs(5))
                .await
                .unwrap();
            assert_eq!(
                cell.pending_consumer.as_ref().unwrap().lock().as_ref(),
                Some(&fiber.id())
            );
            fiber.dispose().await.unwrap();
        }
        assert_eq!(consumer.state(), FiberState::Active);
        assert_eq!(
            cell.provider_target.lock().as_ref().unwrap().fiber.id(),
            provider.id(),
            "provider adapter capability must belong to its LoadOutcome Fiber"
        );
        assert_eq!(
            cell.consumer_target.lock().as_ref().unwrap().fiber.id(),
            consumer.id(),
            "consumer adapter capability must belong to its LoadOutcome Fiber"
        );
        if cell.consumer != Language::Rust {
            assert_eq!(
                spawned(outcome, &cell.mismatch_id).state(),
                FiberState::Active
            );
        } else {
            let Some(EntryOutcome::Failed {
                failure:
                    cordis_loader::outcome::LoaderFailure::Spawn(
                        cordis_core::lifecycle::SpawnError::InitialApply(failure),
                    ),
                ..
            }) = outcome.entry(&cell.mismatch_id)
            else {
                panic!("expected a native initial apply failure");
            };
            assert_eq!(
                failure.kind(),
                cordis_core::lifecycle::PluginFailureKind::ReturnedError
            );
            assert_eq!(
                failure.diagnostic(),
                PortableServiceError::ContractMismatch {
                    service: GeneratedEcho::service_name(),
                }
                .to_string(),
            );
        }
    }

    for cell in &cells {
        let mut provider_target = cell.provider_target.lock().clone().unwrap();
        let mut consumer_target = cell.consumer_target.lock().clone().unwrap();
        let mismatch_target = cell.mismatch_target.lock().clone();
        provider_target.fiber = spawned(outcome, &cell.provider_id);
        consumer_target.fiber = spawned(outcome, &cell.consumer_id);
        let evidence = match cell.consumer {
            Language::Rust => {
                native_consumer_evidence(&provider_target, &consumer_target, &cell.native_reference)
                    .await
            }
            Language::JavaScript => {
                let retained = cell.retained_occurrence.lock().clone().unwrap();
                let replacement = cell.replacement_occurrence.lock().clone().unwrap();
                javascript_consumer_evidence(
                    &consumer_target,
                    cell.consumer_js.as_ref().unwrap(),
                    retained,
                    replacement,
                )
                .await
            }
            Language::Wasm => {
                wasm_consumer_evidence(
                    &provider_target,
                    &consumer_target,
                    mismatch_target.as_ref().unwrap(),
                )
                .await
            }
        };
        for id in [&cell.mismatch_id, &cell.consumer_id, &cell.provider_id] {
            if let EntryOutcome::Spawned { fiber_handle, .. } = outcome.entry(id).unwrap() {
                fiber_handle.dispose().await.unwrap();
            }
        }
        let js_zero = async {
            let mut zero = true;
            if let Some(executor) = &cell.consumer_js {
                zero &= close_v8(Arc::clone(executor)).await;
            }
            if let Some(executor) = &cell.provider_js {
                zero &= close_v8(Arc::clone(executor)).await;
            }
            zero
        }
        .await;
        let wasm_zero = cell
            .provider_wasm
            .iter()
            .chain(cell.consumer_wasm.iter())
            .all(|executor| executor.observer().resources() == WasmResourceSnapshot::default());
        let fiber_zero = [&cell.provider_id, &cell.consumer_id, &cell.mismatch_id]
            .iter()
            .all(|id| match outcome.entry(id).unwrap() {
                EntryOutcome::Spawned { fiber_handle, .. } => {
                    fiber_handle.state() == FiberState::Disposed
                }
                EntryOutcome::Failed { .. } => true,
                _ => false,
            });
        assert_semantic_set(
            cell.provider,
            cell.consumer,
            &evidence,
            fiber_zero && js_zero && wasm_zero,
        );
        t100_cells.push(serde_json::json!({
            "provider": format!("{:?}", cell.provider).to_ascii_lowercase(),
            "consumer": format!("{:?}", cell.consumer).to_ascii_lowercase(),
            "contract": {
                "namespace": "cordis.test",
                "package": "generated",
                "interface": "echo",
                "version": "1.0.0",
                "schemaSha256": "3857e2358d9a8b771cf95b483f10d3f9cecc8a03e09e5d4d0546cca36c5ebc52"
            },
            "mismatch": {
                "stage": "contract-lookup",
                "kind": evidence.mismatch_kind,
                "terminal": if cell.consumer == Language::Rust { "failed-apply" } else { "active-diagnostic" }
            },
            "stale": {
                "stage": "retained-reference-invoke",
                "kind": evidence.stale_kind,
                "replacementOccurrenceDistinct": evidence.initial_occurrence != evidence.replacement_occurrence,
                "replacementResponse": {"text": evidence.replacement_text, "bytes": evidence.replacement_bytes}
            },
            "terminal": {
                "fibers": if fiber_zero { "zero" } else { "nonzero" },
                "adapter": if js_zero && wasm_zero { "zero" } else { "nonzero" }
            }
        }));
    }
    println!(
        "T100_RECEIPT={}",
        serde_json::json!({
            "ticket": "T100",
            "authority": "core-service-store",
            "cells": t100_cells,
            "core": {"services": "zero", "fibers": "root-only"}
        })
    );
}
