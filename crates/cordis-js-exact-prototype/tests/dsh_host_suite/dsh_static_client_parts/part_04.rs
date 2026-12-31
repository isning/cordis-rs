{
    if verify_managed {
        let effective_disabled = executor
            .call_service_json(&loader, "loader", "effectiveDisabled", Vec::new())
            .await
            .expect("managed Loader evaluates row disabled state in its own Context");
        let effective_disabled =
            serde_json::from_value::<BTreeMap<String, bool>>(effective_disabled)
                .expect("Loader effective disabled map");
        if verify_sessions {
            assert_eq!(
                effective_disabled.get("plugin-manager"),
                Some(&false),
                "T074 profileContext must enable the original plugin-manager row",
            );
        }
        let (plan, catalog, ids) = composition
            .into_managed_plan(&effective_disabled)
            .expect("T072 managed plan");
        let load =
            tokio::time::timeout(Duration::from_secs(60), plan.load_managed(&root, &catalog))
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "T124 managed graph admission timed out before handoff: {:?}",
                        executor.snapshot()
                    )
                });
        for startup in load.startup() {
            assert!(
                !matches!(
                    startup.state(),
                    cordis_loader::ManagedStartupState::Failed { .. }
                ),
                "T072 managed startup failure for {:?}: {:?}",
                ids.iter()
                    .find_map(|(key, (id, _))| (id == startup.id()).then_some(key)),
                startup.state(),
            );
        }
        managed_bridge.bind(load.clone(), catalog.clone(), ids.clone());
        if verify_stage {
            let restart_id = &ids
                .get("ui-brand-official")
                .expect("T082 official brand occurrence")
                .0;
            stage_restart = Some((
                load.clone(),
                catalog.clone(),
                restart_id.clone(),
                ids.clone(),
                stage_packages.expect("T082 staged package inventory"),
            ));
        }
        if verify_loader_activation {
            let (preset_id, _) = ids
                .get("preset-standard")
                .expect("T121 standard preset occurrence identity");
            let preset = load
                .entry(preset_id)
                .expect("T121 standard preset retained by managed Loader");
            tokio::time::timeout(Duration::from_secs(60), async {
                loop {
                    match preset.state() {
                        Some(FiberState::Active | FiberState::Failed) => break,
                        None | Some(FiberState::Disposed) => {
                            panic!("T121 standard preset retired before activation");
                        }
                        _ => tokio::time::sleep(Duration::from_millis(25)).await,
                    }
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "T121 standard preset activation timed out: {:?}; diagnostics: {:?}",
                    ids.iter()
                        .map(|(name, (id, _))| {
                            (name, load.entry(id).and_then(|entry| entry.state()))
                        })
                        .filter(|(_, state)| *state != Some(FiberState::Active))
                        .collect::<Vec<_>>(),
                    executor.snapshot().host_diagnostics(),
                )
            });
            assert_eq!(
                preset.state(),
                Some(FiberState::Active),
                "T121 standard preset must finish its official async-generator init Effect",
            );
            let preset = executor
                .call_service_json(
                    &loader,
                    "agentPresets",
                    "readDocument",
                    vec![json!("standard")],
                )
                .await
                .expect("T121 official preset registry reads standard");
            assert_eq!(preset["agentPreset"], "standard");
            assert!(
                preset["content"]
                    .as_str()
                    .is_some_and(|value| !value.is_empty())
            );
            shutdown_graph(&root, &executor, Some(load), None, loader.id()).await;
            assert_eq!(owned_loopback_listeners(), before);
            return;
        }
        if verify_settings_mutate {
            let (theme_id, _) = ids.get("ui-theme").expect("T072 managed ui-theme identity");
            managed_theme_fiber_id = load
                .entry(theme_id)
                .expect("T072 managed ui-theme occurrence")
                .fiber_id();
        }
        if verify_profile {
            let mount = spawn_package(
                &root,
                &executor,
                &domain,
                "t072/profile-mount",
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("fixtures/scenarios/t072-profile-mount"),
                json!({
                    "path": settings_mount_path.as_ref().unwrap(),
                    "module": deno_core::ModuleSpecifier::from_file_path(upstream.join("packages/boot/app-boot/lib/index.js")).unwrap().to_string(),
                    "moduleBaseUrl": upstream.join("package.json").to_string_lossy(),
                    "probeEntryId": verify_settings_mutate.then_some("ui-theme"),
                }),
            )
            .await;
            mount
                .ready()
                .await
                .expect("T072 managed root Include mount");
            assert_eq!(mount.state(), FiberState::Active);
            profile_mount = Some(mount.id());
            admitted.push(("t072-profile-mount".to_owned(), mount));
        }
        if verify_sessions {
            let mock = spawn_package(
                &root,
                &executor,
                &domain,
                "t074/mock-model",
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("fixtures/scenarios/t074-mock-model"),
                json!({
                    "llmModule": deno_core::ModuleSpecifier::from_file_path(
                        upstream.join("packages/llm/llm/lib/index.js")
                    ).unwrap().to_string(),
                    "failAfterAccept": verify_prompt_receipt,
                    "scriptedTool": verify_interaction.then(|| json!({
                        "name": "ask_user_question",
                        "callId": "t081-question",
                        "arguments": {
                            "questions": [{
                                "id": "confirm",
                                "header": "T081",
                                "question": "Continue with T081?",
                                "options": [{ "label": "Proceed", "description": "Settle the original interaction." }],
                            }],
                        },
                    })),
                }),
            )
            .await;
            mock.ready()
                .await
                .expect("T074 mock model adapter activation");
            assert_eq!(mock.state(), FiberState::Active);
            admitted.push(("t074-mock-model".to_owned(), mock));
            let preset = executor
                .call_service_json(
                    &loader,
                    "agentPresets",
                    "readDocument",
                    vec![json!("standard")],
                )
                .await
                .expect("T074 official preset registry reads standard before browser startup");
            assert_eq!(preset["agentPreset"], "standard");
            assert!(
                preset["content"]
                    .as_str()
                    .is_some_and(|value| !value.is_empty())
            );
        }
        managed = Some(load);
        managed_ids = Some(ids);
    } else {
        for (row, preparation) in composition.into_ordered_occurrences() {
            if row.enablement() != "enabled" {
                continue;
            }
            let prepared = preparation.unwrap_or_else(|failure| {
                panic!(
                    "package `{}` row `{}` failed at {} / {}: {}",
                    row.package(),
                    row.id(),
                    failure.phase().as_str(),
                    failure.terminal_state().as_str(),
                    failure.diagnostic(),
                )
            });
            let handle =
                cordis_core::__internal::admit_prepared_retaining_initial_failure(&root, prepared)
                    .await
                    .unwrap_or_else(|error| panic!("row `{}` admission failed: {error}", row.id()));
            admitted.push((row.id().to_owned(), handle));
        }
    }
    if !verify_managed {
        tokio::time::timeout(
            Duration::from_secs(60),
            join_all(admitted.iter().map(|(_, fiber)| fiber.ready())),
        )
        .await
        .expect("official Web graph settlement timed out");
    }

    let web_rows = [
        "web-startup",
        "webserver",
        "web-runtime",
        "modules",
        "connection",
        "typert-loader",
        "remote-access",
        "typert-gateway",
        "plugin-inventory",
    ];
    if !verify_managed {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let settled = web_rows.into_iter().chain(["preset-standard"]).all(|id| {
                    matches!(
                        admitted
                            .iter()
                            .find(|(row, _)| row == id)
                            .unwrap()
                            .1
                            .state(),
                        FiberState::Active | FiberState::Failed
                    )
                });
                if settled {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("official Web profile activation timed out");
    } else {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let settled = web_rows.into_iter().chain(["preset-standard"]).all(|id| {
                    let (entry_id, _) = managed_ids.as_ref().unwrap().get(id).unwrap();
                    matches!(
                        managed
                            .as_ref()
                            .unwrap()
                            .entry(entry_id)
                            .and_then(|entry| entry.state()),
                        Some(FiberState::Active | FiberState::Failed)
                    )
                });
                if settled {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            let states = managed_ids
                .as_ref()
                .unwrap()
                .iter()
                .filter_map(|(name, (id, _))| {
                    let state = managed
                        .as_ref()
                        .unwrap()
                        .entry(id)
                        .and_then(|entry| entry.state());
                    (state != Some(FiberState::Active)).then_some((name, state))
                })
                .collect::<Vec<_>>();
            panic!(
                "managed official Web profile activation timed out: {states:?}; diagnostics: {:?}",
                executor.snapshot().host_diagnostics(),
            )
        });
    }

    if verify_sessions {
        let preset = executor
            .call_service_json(
                &loader,
                "agentPresets",
                "readDocument",
                vec![json!("standard")],
            )
            .await
            .expect("T124 official preset registry reads standard");
        assert_eq!(preset["agentPreset"], "standard");
        assert!(
            preset["content"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        );
    }

    for id in web_rows {
        let state = if verify_managed {
            let (entry_id, _) = managed_ids.as_ref().unwrap().get(id).unwrap();
            managed
                .as_ref()
                .unwrap()
                .entry(entry_id)
                .unwrap()
                .state()
                .unwrap()
        } else {
            admitted
                .iter()
                .find(|(row, _)| row == id)
                .unwrap()
                .1
                .state()
        };
        if state == FiberState::Failed {
            panic!("official {id} row failed");
        }
        assert_eq!(
            state,
            FiberState::Active,
            "official {id} row must activate: {:?}",
            root.runtime_snapshot()
        );
    }
}
