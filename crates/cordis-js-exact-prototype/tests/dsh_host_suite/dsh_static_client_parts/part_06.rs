{
    if verify_event_reconnect {
        assert_eq!(
            browser["eventReconnect"]["before"]["event"],
            "commands/change"
        );
        assert_eq!(browser["eventReconnect"]["before"]["args"], json!([]));
        assert_eq!(browser["eventReconnect"]["interrupted"], true);
        assert_eq!(browser["eventReconnect"]["generationCount"], 2);
        assert!(has_id(&browser["eventReconnect"]["initialRequestId"]));
        assert!(has_id(&browser["eventReconnect"]["replacementRequestId"]));
        assert_ne!(
            browser["eventReconnect"]["initialRequestId"],
            browser["eventReconnect"]["replacementRequestId"],
            "T070 reconnect must use a new physical WebSocket generation"
        );
        assert_eq!(
            browser["eventReconnect"]["after"]["event"],
            "commands/change"
        );
        assert_eq!(browser["eventReconnect"]["after"]["args"], json!([]));
    }
    if verify_settings {
        assert_eq!(browser["settingsRead"]["status"], 200);
        assert_eq!(browser["settingsRead"]["body"]["result"]["ok"], true);
        let namespaces = browser["settingsRead"]["body"]["result"]["value"]["namespaces"]
            .as_array()
            .expect("T071 Settings describe returns namespaces");
        assert!(
            !namespaces.is_empty(),
            "T071 Settings model must not be empty"
        );
        assert!(namespaces.iter().any(|namespace| {
            namespace["schema"].is_object()
                && namespace.get("value").is_some()
                && namespace["revision"].is_number()
        }));
        assert_eq!(browser["settingsUi"]["opened"], true);
        assert_eq!(browser["settingsUi"]["via"], "account-menu");
        assert_eq!(
            browser["settingsUi"]["evidence"]["namespace"]["ns"],
            "ui-theme"
        );
        assert_eq!(
            browser["settingsUi"]["evidence"]["control"]["pressed"],
            "true"
        );
        assert!(
            browser["settingsUi"]["evidence"]["control"]["choices"]
                .as_array()
                .is_some_and(|choices| choices.len() >= 3)
        );
        assert!(
            browser["settingsUi"]["text"]
                .as_str()
                .is_some_and(|text| !text.is_empty())
        );
        if !settings_mutation_expected {
            assert!(
                browser["rpc"]
                    .as_array()
                    .is_some_and(|requests| requests.iter().all(|request| request["postData"]
                        .as_str()
                        .is_none_or(|body| !body.contains("settings/mutate")
                            && !body.contains("settings/update")
                            && !body.contains("settings/replace"))))
            );
        }
        let requests = browser["requests"]
            .as_array()
            .expect("T071 records every browser request pathname");
        assert!(
            requests
                .iter()
                .any(|request| request["pathname"] == "/api/settings/describe")
        );
        if !settings_mutation_expected {
            assert!(requests.iter().all(|request| !matches!(
                request["pathname"].as_str(),
                Some("/api/settings/mutate" | "/api/settings/update" | "/api/settings/replace")
            )));
        } else {
            let mutation = &browser["settingsUi"]["mutation"];
            assert!(
                mutation["current"]["revision"].as_u64().unwrap()
                    > mutation["before"]["revision"].as_u64().unwrap(),
                "T072 mutation must advance the Settings revision"
            );
            assert_ne!(
                mutation["current"]["value"]["preference"],
                mutation["before"]["value"]["preference"]
            );
            assert_eq!(
                mutation["conflict"]["body"]["result"]["error"]["code"],
                "settings/conflict"
            );
            assert_eq!(
                mutation["invalid"]["body"]["result"]["error"]["code"],
                "settings/rejected"
            );
            assert_eq!(
                mutation["invalid"]["body"]["result"]["error"]["message"],
                "invalid config:\n  - $.preference expected \"light\" | \"dark\" | \"system\" but got \"t072-invalid-theme\" (at preference)"
            );
            assert_eq!(
                mutation["invalid"]["body"]["result"]["error"]["details"],
                json!({ "ns": "ui-theme" })
            );
            assert_eq!(mutation["statePreservedAfterConflict"], true);
            assert_eq!(mutation["statePreservedAfterInvalid"], true);
            assert_eq!(mutation["renderedSelection"], "true");
            assert_eq!(mutation["volatile"]["result"]["body"]["result"]["ok"], true);
            let volatile_before = mutation["volatile"]["before"]["revision"]
                .as_u64()
                .expect("T072 pre-mutation volatile revision");
            let volatile_current = mutation["volatile"]["current"]["revision"]
                .as_u64()
                .expect("T072 post-mutation volatile revision");
            assert!(volatile_current > volatile_before);
            assert_eq!(
                mutation["volatile"]["current"]["value"]["welcomeNoticeVersion"],
                mutation["volatile"]["value"]
            );
            let (theme_id, _) = managed_ids
                .as_ref()
                .unwrap()
                .get("ui-theme")
                .expect("T072 managed ui-theme identity after mutation");
            let current_theme = managed
                .as_ref()
                .unwrap()
                .entry(theme_id)
                .expect("T072 managed ui-theme occurrence after mutation");
            assert!(
                managed_theme_fiber_id.is_some(),
                "T072 initial theme Fiber identity"
            );
            assert_eq!(
                current_theme.fiber_id(),
                managed_theme_fiber_id,
                "official live update preserves the Core Fiber identity"
            );
            assert_eq!(
                current_theme.configuration().unwrap()["preference"],
                mutation["current"]["value"]["preference"],
                "managed declaration follows the official Entry update"
            );
            let update_probe = executor
                .call_service_json(&loader, "t072UpdateProbe", "snapshot", Vec::new())
                .await
                .expect("T072 plugin-owned update probe");
            assert_eq!(update_probe["id"], "ui-theme");
            assert_eq!(update_probe["sameUid"], true);
            assert_eq!(
                update_probe["rawPreference"], mutation["current"]["value"]["preference"],
                "plugin raw configuration follows the official Entry update"
            );
            assert_eq!(
                update_probe["internalUpdateCount"].as_u64(),
                Some(0),
                "volatile-only official Entry update does not enter the ordinary update waterfall"
            );
            assert!(
                update_probe["volatileUpdates"]
                    .as_array()
                    .is_some_and(|updates| !updates.is_empty()),
                "plugin-owned loader/volatile-update observes the accepted volatile update: {update_probe}"
            );
            assert_eq!(
                update_probe["commitPreferences"].as_array().map(Vec::len),
                Some(0),
                "official Entry update suppresses the internal persistence notification"
            );
            let patch = fs::read_to_string(
                settings_profile_dir
                    .as_ref()
                    .unwrap()
                    .join("cordis.patch.yml"),
            )
            .expect("T072 persisted patch");
            assert!(patch.contains("ui-theme") && patch.contains("preference"));
            let app_boot = deno_core::ModuleSpecifier::from_file_path(
                upstream.join("packages/boot/app-boot/lib/index.js"),
            )
            .expect("T072 app-boot entry URL");
            let compose = Command::new(&node)
                .arg("--input-type=module")
                .arg("-e")
                .arg(format!(
                    "import {{composeEntries,loadProfileDirectory}} from {}; const loaded=loadProfileDirectory('dsh',process.argv[1],process.argv[2]); const flatten=rows=>rows.flatMap(row=>[row,...row.group&&Array.isArray(row.config)?flatten(row.config):[]]); const row=flatten(composeEntries([...loaded.layers.map(layer=>layer.patches),loaded.patches])).find(row=>row.id==='ui-theme'); process.stdout.write(JSON.stringify(row?.config??null));",
                    serde_json::to_string(app_boot.as_str()).unwrap(),
                ))
                .arg(settings_profile_dir.as_ref().unwrap())
                .arg(upstream.join("package.json"))
                .output()
                .expect("T072 fresh profile composition process");
            assert!(
                compose.status.success(),
                "fresh profile composition failed: {}",
                String::from_utf8_lossy(&compose.stderr)
            );
            let rehydrated: serde_json::Value =
                serde_json::from_slice(&compose.stdout).expect("T072 composed profile config");
            assert_eq!(
                rehydrated["preference"], mutation["current"]["value"]["preference"],
                "fresh profile process rehydrates the exact selected preference"
            );
        }
        let mux_frames = browser["muxFrames"]
            .as_array()
            .expect("T071 decodes original mux WebSocket frames");
        assert!(
            !mux_frames.is_empty(),
            "T071 must observe original mux traffic"
        );
        assert!(mux_frames.iter().all(|frame| {
            frame["direction"].is_string()
                && frame.get("value").is_some()
                && (settings_mutation_expected
                    || serde_json::to_string(&frame["value"]).is_ok_and(|value| {
                        !value.contains("settings/mutate")
                            && !value.contains("settings/update")
                            && !value.contains("settings/replace")
                    }))
        }));
        assert_eq!(loader.state(), FiberState::Active);
        if let Some(previous) = &previous_restart {
            let expected = previous["selectedPreference"]
                .as_str()
                .expect("T073 persisted selected preference");
            assert_eq!(selected_preference.as_deref(), Some(expected));
            let (theme_id, _) = managed_ids
                .as_ref()
                .unwrap()
                .get("ui-theme")
                .expect("T073 managed ui-theme identity");
            assert_eq!(
                managed
                    .as_ref()
                    .unwrap()
                    .entry(theme_id)
                    .expect("T073 managed ui-theme occurrence")
                    .configuration()
                    .expect("T073 effective ui-theme configuration")["preference"],
                expected,
                "fresh managed declaration must restore the persisted official Settings value"
            );
        }
    }
    if verify_plugin_lazy {
        assert_eq!(browser["pluginUi"]["panelClicked"], true);
        assert_eq!(browser["pluginUi"]["initialPage"]["present"], true);
        assert_eq!(browser["pluginUi"]["initialPage"]["busy"], "false");
        assert_eq!(browser["pluginUi"]["page"]["present"], true);
        assert_eq!(browser["pluginUi"]["page"]["busy"], "false");
        let packages = browser["pluginUi"]["page"]["packages"].as_array().unwrap();
        let items = browser["pluginUi"]["page"]["items"].as_array().unwrap();
        assert!(!packages.is_empty() || !items.is_empty());
        assert_eq!(
            browser["pluginUi"]["detail"]["id"],
            browser["pluginUi"]["subject"]["id"]
        );
        assert_eq!(browser["pluginUi"]["listRpc"]["status"], 200);
        assert_eq!(browser["pluginUi"]["lazyBefore"], 0);
        assert_eq!(browser["pluginUi"]["lazyChunk"]["status"], 200);
        assert_eq!(browser["pluginUi"]["lazyChunk"]["terminalMounted"], true);
    }
    if verify_interaction {
        assert_eq!(browser["interactionUi"]["prompt"]["status"], 200);
        assert_eq!(
            browser["interactionUi"]["prompt"]["body"]["result"]["ok"],
            true
        );
        assert_eq!(browser["interactionUi"]["pending"]["option"], true);
        assert_eq!(browser["interactionUi"]["answered"]["optionClicked"], true);
        assert_eq!(browser["interactionUi"]["answered"]["submitClicked"], true);
        assert_eq!(browser["interactionUi"]["settled"]["pending"], false);
        assert_eq!(
            browser["interactionUi"]["call"]["name"],
            "ask_user_question"
        );
        assert_eq!(
            browser["interactionUi"]["result"]["callId"],
            browser["interactionUi"]["call"]["callId"]
        );
        assert_eq!(browser["interactionUi"]["result"]["isError"], false);
    }
    let resources = browser["resources"].as_array().unwrap();
    for batch in graph["batches"].as_array().unwrap() {
        assert!(
            resources.iter().any(|resource| resource
                .as_str()
                .is_some_and(|url| url.contains(batch["url"].as_str().unwrap()))),
            "Chromium did not load official batch {}",
            batch["url"]
        );
    }

}
