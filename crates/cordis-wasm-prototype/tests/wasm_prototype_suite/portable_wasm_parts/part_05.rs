
pub(crate) fn register_capability_matrix(
    catalog: &mut PreparedTargetCatalogBuilder,
    plan: &mut LoadPlanBuilder,
) -> Vec<MatrixCell> {
    assert_eq!(
        GeneratedCapabilityStream::contract(),
        generated_capability_stream_contract()
    );
    assert_eq!(
        GeneratedStreamControl::service_name().as_str(),
        "cordis.test.generated.stream-control"
    );
    let mut cells = Vec::new();
    let mut ordinal = 0;

    for source in MatrixLanguage::ALL {
        for destination in MatrixLanguage::ALL {
            ordinal += 1;
            let realm = format!("capability-matrix-{ordinal}");
            let provider_key = format!("capability-matrix/{ordinal}/provider");
            let source_key = format!("capability-matrix/{ordinal}/source");
            let controller_key = format!("capability-matrix/{ordinal}/stream-controller");
            let provider_config = matrix_config(ordinal, "provider", destination, &provider_key);
            let source_config = matrix_config(ordinal, "source", source, &source_key);
            let controller_config =
                matrix_config(ordinal, "stream-controller", source, &controller_key);
            let provider_target = Arc::new(Mutex::new(None));
            let source_target = Arc::new(Mutex::new(None));
            let source_capture = Arc::new(ForeignContextCapture::default());
            let callback_ledger: Arc<Mutex<Vec<MatrixCallbackEntry>>> =
                Arc::new(Mutex::new(Vec::new()));
            let retained = Arc::new(NativeMatrixRetained::default());
            let mut provider_v8 = None;
            let mut source_v8 = None;
            let mut controller_v8 = None;
            let mut provider_wasm = None;
            let mut source_wasm = None;
            let mut controller_wasm = None;

            match destination {
                MatrixLanguage::Rust => {
                    let expected = provider_config.clone();
                    let target = Arc::clone(&provider_target);
                    let retained = Arc::clone(&retained);
                    catalog
                        .add_ready(
                            matrix_identity(&provider_key, destination),
                            move |request: PluginRequest<'_>| {
                                validate_matrix_request(request, &expected)?;
                                let plugin = MatrixCapturedNative {
                                    inner: NativeMatrixProvider(Arc::clone(&retained)),
                                    target: Arc::clone(&target),
                                };
                                Ok(PreparedPlugin::from_input(plugin, ()))
                            },
                        )
                        .unwrap();
                }
                MatrixLanguage::V8 => {
                    let domain = V8CompatibilityDomainId::new(format!(
                        "capability-matrix/{ordinal}/provider"
                    ))
                    .unwrap();
                    let executor = start_v8(domain.clone());
                    provider_v8 = Some(Arc::clone(&executor));
                    let expected = provider_config.clone();
                    let target = Arc::clone(&provider_target);
                    let key = provider_key.clone();
                    catalog
                        .add_ready(
                            matrix_identity(&provider_key, destination),
                            move |request: PluginRequest<'_>| {
                                validate_matrix_request(request, &expected)?;
                                Ok(matrix_captured_v8(
                                    Arc::clone(&executor),
                                    key.clone(),
                                    V8GuestConfig::portable_capability_matrix_provider(
                                        domain.clone(),
                                    ),
                                    Arc::clone(&target),
                                ))
                            },
                        )
                        .unwrap();
                }
                MatrixLanguage::Wasm => {
                    let executor = Arc::new(WasmExecutor::new().unwrap());
                    provider_wasm = Some(Arc::clone(&executor));
                    let expected = provider_config.clone();
                    let target = Arc::clone(&provider_target);
                    let key = provider_key.clone();
                    catalog
                        .add_ready(
                            matrix_identity(&provider_key, destination),
                            move |request: PluginRequest<'_>| {
                                validate_matrix_request(request, &expected)?;
                                Ok(matrix_captured_wasm(
                                    Arc::clone(&executor),
                                    key.clone(),
                                    "portable-capability-matrix-stream-destination",
                                    None,
                                    Arc::clone(&target),
                                ))
                            },
                        )
                        .unwrap();
                }
            }

            match source {
                MatrixLanguage::Rust => {
                    let expected = source_config.clone();
                    let target = Arc::clone(&source_target);
                    let capture = Arc::clone(&source_capture);
                    let key = source_key.clone();
                    catalog
                        .add_ready(
                            matrix_identity(&source_key, source),
                            move |request: PluginRequest<'_>| {
                                validate_matrix_request(request, &expected)?;
                                let plugin = MatrixCapturedForeign {
                                    inner: ForeignPlugin::new(
                                        key.clone(),
                                        Arc::new(CaptureExecutor(Arc::clone(&capture))),
                                    ),
                                    target: Arc::clone(&target),
                                };
                                let input = plugin.prepare(()).unwrap();
                                Ok(PreparedPlugin::from_input(plugin, input))
                            },
                        )
                        .unwrap();
                }
                MatrixLanguage::V8 => {
                    let domain =
                        V8CompatibilityDomainId::new(format!("capability-matrix/{ordinal}/source"))
                            .unwrap();
                    let executor = start_v8(domain.clone());
                    source_v8 = Some(Arc::clone(&executor));
                    let expected = source_config.clone();
                    let target = Arc::clone(&source_target);
                    let key = source_key.clone();
                    let source_workload = if destination == MatrixLanguage::Wasm {
                        let controller_domain = V8CompatibilityDomainId::new(format!(
                            "capability-matrix/{ordinal}/stream-controller"
                        ))
                        .unwrap();
                        let controller_executor = start_v8(controller_domain.clone());
                        controller_v8 = Some(Arc::clone(&controller_executor));
                        let expected = controller_config.clone();
                        let target = Arc::new(Mutex::new(None));
                        let key = controller_key.clone();
                        catalog
                            .add_ready(
                                matrix_identity(&controller_key, source),
                                move |request: PluginRequest<'_>| {
                                    validate_matrix_request(request, &expected)?;
                                    Ok(matrix_captured_v8(
                                        Arc::clone(&controller_executor),
                                        key.clone(),
                                        V8GuestConfig::portable_capability_matrix_stream_controller(
                                            controller_domain.clone(),
                                        ),
                                        Arc::clone(&target),
                                    ))
                                },
                            )
                            .unwrap();
                        V8GuestConfig::portable_capability_matrix_stream_bootstrap(
                            domain.clone(),
                            source_key.clone(),
                        )
                    } else {
                        V8GuestConfig::portable_capability_matrix_source(
                            domain.clone(),
                            source_key.clone(),
                        )
                    };
                    catalog
                        .add_ready(
                            matrix_identity(&source_key, source),
                            move |request: PluginRequest<'_>| {
                                validate_matrix_request(request, &expected)?;
                                Ok(matrix_captured_v8(
                                    Arc::clone(&executor),
                                    key.clone(),
                                    source_workload.clone(),
                                    Arc::clone(&target),
                                ))
                            },
                        )
                        .unwrap();
                }
                MatrixLanguage::Wasm => {
                    let executor = Arc::new(WasmExecutor::new().unwrap());
                    source_wasm = Some(Arc::clone(&executor));
                    let expected = source_config.clone();
                    let target = Arc::clone(&source_target);
                    let key = source_key.clone();
                    let source_identity = source_key.clone();
                    let source_command = if destination == MatrixLanguage::Wasm {
                        let controller_executor = Arc::new(WasmExecutor::new().unwrap());
                        controller_wasm = Some(Arc::clone(&controller_executor));
                        let expected = controller_config.clone();
                        let target = Arc::new(Mutex::new(None));
                        let key = controller_key.clone();
                        catalog
                            .add_ready(
                                matrix_identity(&controller_key, source),
                                move |request: PluginRequest<'_>| {
                                    validate_matrix_request(request, &expected)?;
                                    Ok(matrix_captured_wasm(
                                        Arc::clone(&controller_executor),
                                        key.clone(),
                                        "portable-capability-matrix-stream-controller",
                                        None,
                                        Arc::clone(&target),
                                    ))
                                },
                            )
                            .unwrap();
                        "portable-capability-matrix-stream-bootstrap"
                    } else {
                        "portable-capability-consume"
                    };
                    catalog
                        .add_ready(
                            matrix_identity(&source_key, source),
                            move |request: PluginRequest<'_>| {
                                validate_matrix_request(request, &expected)?;
                                Ok(matrix_captured_wasm(
                                    Arc::clone(&executor),
                                    key.clone(),
                                    source_command,
                                    Some(source_identity.clone()),
                                    Arc::clone(&target),
                                ))
                            },
                        )
                        .unwrap();
                }
            }

            let provider_id =
                matrix_entry(plan, None, &provider_key, &realm, provider_config, None);
            let controller_id =
                if destination == MatrixLanguage::Wasm && source != MatrixLanguage::Rust {
                    Some(matrix_entry(
                        plan,
                        Some(provider_id.clone()),
                        &controller_key,
                        &realm,
                        controller_config,
                        Some(GeneratedEcho::service_name().as_str()),
                    ))
                } else {
                    None
                };
            let required_source_service =
                if destination == MatrixLanguage::Wasm && source != MatrixLanguage::Rust {
                    GeneratedStreamControl::service_name()
                } else {
                    GeneratedEcho::service_name()
                };
            let source_id = matrix_entry(
                plan,
                controller_id.clone().or_else(|| Some(provider_id.clone())),
                &source_key,
                &realm,
                source_config,
                Some(required_source_service.as_str()),
            );
            cells.push(MatrixCell {
                source,
                destination,
                source_id,
                provider_id,
                controller_id,
                provider_target,
                source_target,
                source_capture,
                source_identity: source_key,
                callback_ledger,
                retained,
                source_v8,
                provider_v8,
                controller_v8,
                source_wasm,
                provider_wasm,
                controller_wasm,
            });
        }
    }

    cells
}

pub(crate) async fn verify_capability_matrix(
    cells: &[MatrixCell],
    outcome: &LoadOutcome,
    root: &Context,
) -> (Vec<MatrixAssertionReceipt>, Vec<PortableCapabilityOwned>) {
    let mut receipts = cells
        .iter()
        .map(|cell| MatrixAssertionReceipt::new(cell.source, cell.destination))
        .collect::<Vec<_>>();
    let mut rollback_owners = Vec::with_capacity(cells.len());

    for (cell, receipt) in cells.iter().zip(receipts.iter_mut()) {
        let provider_active =
            matrix_spawned(outcome, &cell.provider_id).state() == FiberState::Active;
        let source_active = matrix_spawned(outcome, &cell.source_id).state() == FiberState::Active;
        let controller_active = cell.controller_id.as_ref().is_none_or(|controller_id| {
            matrix_spawned(outcome, controller_id).state() == FiberState::Active
        });
        receipt.prove(
            "happy",
            "all-load-plan-members-active",
            "load-plan-member-states",
            provider_active && source_active && controller_active,
        );
        match cell.source {
            MatrixLanguage::Rust => {
                let context = cell.source_capture.0.lock().clone().unwrap();
                invoke_native_matrix_source(
                    &context,
                    cell.destination == MatrixLanguage::Wasm,
                    &cell.source_identity,
                    Arc::clone(&cell.callback_ledger),
                )
                .await;
            }
            MatrixLanguage::V8 => {}
            MatrixLanguage::Wasm => {
                if cell.destination != MatrixLanguage::Wasm {
                    let context = cell.source_target.lock().clone().unwrap().context;
                    let routing = Routing::Scoped(context.scope());
                    assert!(matches!(
                        context
                            .query::<WasmQueryEvent>(routing, unit_packet())
                            .await
                            .unwrap(),
                        QueryOutcome::Answer(_)
                    ));
                }
            }
        }
        // The test driver runs on the host. Share the cell's Service realm
        // without borrowing the guest Fiber's execution domain.
        let provider_id = matrix_spawned(outcome, &cell.provider_id).id();
        let snapshot = root.runtime_snapshot();
        let realm = snapshot
            .services()
            .iter()
            .find(|service| {
                service.visible()
                    && service.provider() == &provider_id
                    && service.service() == GeneratedEcho::service_name().as_str()
            })
            .expect("matrix provider publishes GeneratedEcho")
            .realm();
        let trigger_context = root
            .with_service_realms([
                (GeneratedEcho::service_name().as_str(), realm.clone()),
                (
                    GeneratedStreamControl::service_name().as_str(),
                    realm.clone(),
                ),
                (CapabilityTrigger::service_name().as_str(), realm.clone()),
            ])
            .unwrap();
        let cell_invocation = format!("{}->{}", cell.source.label(), cell.destination.label());
        let observation = match cell.destination {
            MatrixLanguage::Rust => {
                let response = trigger_context
                    .try_native::<CapabilityTrigger>()
                    .unwrap()
                    .invoke(GeneratedEchoRequest {
                        text: cell_invocation.clone(),
                        suffix: vec![3, 2, 1],
                    })
                    .await
                    .unwrap();
                let marker = "stream:native-provider:true";
                assert_eq!(response.text, format!("{cell_invocation}:{marker}"));
                assert_eq!(response.bytes, [3, 2, 1]);
                cell.retained.observation.lock().take().unwrap()
            }
            MatrixLanguage::V8 => {
                let response = trigger_context
                    .try_native::<CapabilityTrigger>()
                    .unwrap()
                    .invoke(GeneratedEchoRequest {
                        text: cell_invocation.clone(),
                        suffix: vec![3, 2, 1],
                    })
                    .await
                    .unwrap();
                assert_eq!(
                    response.text,
                    format!("{cell_invocation}:stream:v8-provider:true")
                );
                assert_eq!(response.bytes, [3, 2, 1]);
                matrix_v8_observation(cell.provider_v8.as_ref().unwrap())
            }
            MatrixLanguage::Wasm => {
                let marker = match cell.source {
                    MatrixLanguage::Rust => "stream:rust-source",
                    MatrixLanguage::V8 => "stream:v8-source",
                    MatrixLanguage::Wasm => "stream:wasm-source",
                };
                let observed = exercise_generated_wasm_stream(
                    &trigger_context,
                    &format!("{marker}:{cell_invocation}"),
                )
                .await;
                let expected = vec![
                    format!("{marker}:{cell_invocation}:0"),
                    format!("{marker}:{cell_invocation}:1"),
                ];
                assert_eq!(observed.items, expected);
                observed.destination
            }
        };
        let invocation_identity = if cell.destination == MatrixLanguage::Wasm {
            format!("stream:{}-source:{cell_invocation}:0", cell.source.label())
        } else {
            cell_invocation.clone()
        };
        let expected_callback_entry = MatrixCallbackEntry {
            source_identity: cell.source_identity.clone(),
            endpoint_role: "borrow".into(),
            invocation_identity,
            ordinal: 1,
        };
        let callback_entries = match cell.source {
            MatrixLanguage::Rust => cell.callback_ledger.lock().clone(),
            MatrixLanguage::V8 => cell
                .source_v8
                .as_ref()
                .unwrap()
                .snapshot()
                .completed_traces()
                .iter()
                .filter_map(|trace| trace.get("portableCapabilityMatrixCallbackEntry"))
                .map(|entry| MatrixCallbackEntry {
                    source_identity: entry["sourceIdentity"].as_str().unwrap().to_owned(),
                    endpoint_role: entry["role"].as_str().unwrap().to_owned(),
                    invocation_identity: entry["invocationIdentity"].as_str().unwrap().to_owned(),
                    ordinal: entry["ordinal"].as_u64().unwrap(),
                })
                .collect(),
            MatrixLanguage::Wasm => {
                let query_context = cell
                    .provider_target
                    .lock()
                    .clone()
                    .unwrap()
                    .context;
                let queried = query_context
                    .try_native::<GeneratedCallbackLedger>()
                    .unwrap()
                    .invoke(GeneratedCallbackLedgerRequest {
                        source_identity: cell.source_identity.clone(),
                    })
                    .await
                    .unwrap();
                queried.entries
            }
        };
        validate_single_matrix_callback_entry(&callback_entries, &expected_callback_entry)
            .expect("source generation ledger contains one exact callback entry");
        assert_eq!(
            observation.callback_entry_receipt,
            matrix_callback_entry_receipt(&expected_callback_entry)
        );
        receipt.prove(
            "owner-transfer",
            "destination-trigger-retained-owner",
            "destination-owner-commit",
            observation.owner_transfers == 1,
        );
        receipt.prove(
            "borrow",
            "destination-invoked-retained-borrow",
            "destination-borrow-call",
            observation.borrowed_calls == 1,
        );
        receipt.prove(
            "record-variant-bytes",
            "callback-validated-record-variant-bytes",
            "destination-payload-validator",
            observation.payload_validations == 1,
        );
        receipt.prove(
            "callback",
            "source-generation-ledger-has-one-exact-borrow-entry",
            "source-generation-callback-ledger",
            callback_entries == [expected_callback_entry.clone()],
        );
        receipt.prove(
            "future-operation",
            "callback-operation-awaited",
            "capability-operation-settlement",
            observation.futures_settled == 1,
        );
        receipt.prove(
            "stream-backpressure",
            "sender-pending-at-zero-credit-checkpoint",
            "source-core-checkpoint",
            observation.zero_credit_checkpoints == 2,
        );
        receipt.prove(
            "two-item-ordering",
            "receiver-observed-two-items-in-order",
            "source-receiver-sequence",
            observation.ordered_items == 2,
        );

        // This rollback claim must become stale with the source Fiber.
        let source_context = cell.source_target.lock().clone().unwrap().context;
        let foreign = capture_foreign_context(&source_context).unwrap();
        let refused_endpoint: Arc<dyn PortableCapabilityEndpoint> =
            Arc::new(|packet| async move { Ok(packet) });
        let refused_owner = foreign
            .issue_portable_capability(GeneratedCapabilityOwner::contract(), refused_endpoint)
            .unwrap();
        let refused_occurrence = refused_owner.occurrence();
        let refused_packet = ValuePacket {
            root: 1,
            nodes: vec![PortableValueNode::Unit],
        };
        let refused_envelope = PortableCallEnvelope::new(refused_packet)
            .attach_transfer(refused_owner.stage_transfer(unit_core_packet()))
            .map_err(|_| ())
            .unwrap();
        let reference = foreign
            .try_portable(&EchoCarrier::service_name(), &EchoCarrier::contract())
            .unwrap();
        let failure = reference
            .invoke_call(refused_envelope)
            .await
            .expect_err("malformed generated call must be refused before callback work");
        let (error, recovery) = failure.into_recovery();
        assert!(matches!(
            error,
            PortableServiceError::InvalidPacket(
                cordis_core::service::ValuePacketError::InvalidReference
            )
        ));
        let (_, mut transfers, borrows, senders, receivers) = recovery
            .expect("pre-commit refusal returns every staged claim")
            .into_parts();
        receipt.prove(
            "typed-refusal",
            "malformed-call-returned-precommit-recovery",
            "core-precommit-refusal",
            transfers.len() == 1
                && borrows.is_empty()
                && senders.is_empty()
                && receivers.is_empty(),
        );
        let (_, restored_owner) = transfers.remove(0).rollback();
        receipt.prove(
            "rollback",
            "recovered-owner-kept-exact-occurrence",
            "source-owner-recovery",
            restored_owner.occurrence() == refused_occurrence,
        );
        rollback_owners.push(restored_owner);
    }

    (receipts, rollback_owners)
}

use crate::component_import_graph;

/// Leave one generated Component send blocked so the single outcome must
/// cancel an admitted stream call while closing its exact provider generation.
pub(crate) struct PendingCapabilityShutdown {
    sending: tokio::task::JoinHandle<Result<(), PortableServiceError>>,
    publication: cordis_core::observation::ServicePublicationId,
    provider: EntryId,
    fiber: cordis_core::FiberId,
    generation: cordis_loader::ShutdownGeneration,
    observer: cordis_wasm_prototype::WasmObserver,
    stream: cordis_wasm_prototype::WasmStreamSendProbe,
}

impl PendingCapabilityShutdown {
    pub(crate) async fn verify(
        self,
        shutdown: &cordis_loader::outcome::ShutdownReceipt,
        root: &Context,
    ) {
        let error = self.sending.await.unwrap().unwrap_err();
        // The admitted send can observe generation closure before the
        // Service occurrence withdrawal wins caller settlement.
        let closed = match &error {
            PortableServiceError::StaleOccurrence { service } => {
                service == &GeneratedEcho::service_name()
            }
            PortableServiceError::Provider(failure) => {
                failure.code == "capability/matrix-stream-send"
                    && failure.message
                        == r#"Error::StaleGeneration("the current Context generation is closed")"#
            }
            _ => false,
        };
        assert!(
            closed,
            "expected generation retirement or occurrence withdrawal, got {error:?}"
        );
        let member = shutdown
            .members
            .iter()
            .find(|member| member.entry == self.provider)
            .unwrap();
        assert_eq!(member.fiber, self.fiber);
        assert_eq!(member.generation, self.generation);
        assert_eq!(member.claim, cordis_loader::ShutdownClaim::Won);
        assert!(
            !root
                .runtime_snapshot()
                .services()
                .iter()
                .any(|slot| slot.id() == &self.publication)
        );
        assert!(self.stream.was_cancelled_by_generation());
        let terminal = self.stream.terminal.wait_outcome().await.unwrap();
        assert_eq!(
            terminal.winner,
            cordis_core::__internal::PortableTerminalClaim::ProviderDisposal,
        );
        let trace = self.observer.trace();
        let close = format!("guest-close:g{}", self.stream.generation);
        let drop = format!("store-drop:g{}", self.stream.generation);
        let close_index = trace.iter().position(|entry| entry == &close).unwrap();
        let drop_index = trace.iter().position(|entry| entry == &drop).unwrap();
        assert!(close_index < drop_index);
        assert_eq!(self.observer.resources(), WasmResourceSnapshot::default());
    }
}
