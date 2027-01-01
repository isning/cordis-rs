
/// Run the unchanged DSH Web profile acceptance workflow.
pub async fn run_unchanged_web_profile() {
    let verify_stage = std::env::var_os("CORDIS_T082_STAGE").is_some();
    let verify_event_reconnect = std::env::var_os("CORDIS_T070_EVENT_RECONNECT").is_some();
    let verify_settings_read = std::env::var_os("CORDIS_T071_SETTINGS_READ").is_some();
    let verify_loader_activation = std::env::var_os("CORDIS_T121_LOADER_ACTIVATION").is_some();
    let verify_stream_reply = std::env::var_os("CORDIS_T076_STREAM_REPLY").is_some();
    let verify_session_reply =
        std::env::var_os("CORDIS_T074_SESSIONS").is_some() || verify_stream_reply || verify_stage;
    let verify_prompt_receipt = std::env::var_os("CORDIS_T075_PROMPT_RECEIPT").is_some();
    let verify_file_transfer = std::env::var_os("CORDIS_T078_FILE_TRANSFER").is_some();
    let verify_plugin_lazy = std::env::var_os("CORDIS_T080_PLUGIN_LAZY").is_some();
    let verify_interaction = std::env::var_os("CORDIS_T081_INTERACTION").is_some();
    let verify_terminal_shell =
        std::env::var_os("CORDIS_T079_TERMINAL_SHELL").is_some() || verify_plugin_lazy;
    let verify_workspace_files =
        std::env::var_os("CORDIS_T077_WORKSPACE_FILES").is_some() || verify_file_transfer;
    let verify_sessions = verify_session_reply
        || verify_prompt_receipt
        || verify_workspace_files
        || verify_terminal_shell
        || verify_interaction;
    let restart_phase = std::env::var_os("CORDIS_T073_RESTART_PHASE").map(|phase| {
        let phase = phase.into_string().expect("T073 phase is valid UTF-8");
        assert!(
            matches!(phase.as_str(), "write" | "read"),
            "T073 phase must be write or read"
        );
        phase
    });
    let verify_host_restart = restart_phase.is_some();
    let restart_read = restart_phase.as_deref() == Some("read");
    let verify_settings_mutate =
        std::env::var_os("CORDIS_T072_SETTINGS_MUTATE").is_some() || verify_host_restart;
    let settings_mutation_expected = verify_settings_mutate && !restart_read;
    let verify_settings = verify_settings_read || verify_settings_mutate;
    let verify_profile = verify_settings || verify_sessions;
    let verify_managed = verify_profile || verify_loader_activation || verify_stage;
    let runtime = runtime_directory();
    if verify_workspace_files || verify_terminal_shell {
        let default_workspace = runtime.path().join("deepseek-harness/default-workspace");
        fs::create_dir_all(&default_workspace)
            .expect("managed browser stage fixture: create default workspace");
        let workspace = default_workspace.join("t077-workspace");
        if verify_workspace_files {
            fs::create_dir_all(&workspace).expect("T077 stage fixture: create workspace directory");
            fs::write(
                workspace.join("hello.txt"),
                b"T077 workspace text\nsecond line\n",
            )
            .expect("T077 stage fixture: write text file");
            fs::write(workspace.join("binary.bin"), b"T077\0binary\xff")
                .expect("T077 stage fixture: write unreadable text file");
            if verify_file_transfer {
                fs::write(
                    runtime.path().join("t078-upload.bin"),
                    b"T078\0upload\xff\x80",
                )
                .expect("T078 stage fixture: write upload source");
                fs::create_dir_all(runtime.path().join("t078-downloads"))
                    .expect("T078 stage fixture: create download directory");
            }
        }
    }
    let upstream =
        PathBuf::from(std::env::var_os("CORDIS_T067_DSH_ROOT").expect("CORDIS_T067_DSH_ROOT"));
    let restart_receipt = std::env::var_os("CORDIS_T073_RECEIPT").map(PathBuf::from);
    let previous_restart = restart_read.then(|| {
        let receipt = restart_receipt
            .as_ref()
            .expect("CORDIS_T073_RECEIPT for restart read phase");
        let value: serde_json::Value =
            serde_json::from_slice(&fs::read(receipt).expect("T073 first Host terminal receipt"))
                .expect("T073 terminal receipt JSON");
        let old_port = value["listenerPort"]
            .as_u64()
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port != 0)
            .expect("T073 old listener port is a nonzero TCP port");
        assert!(
            TcpStream::connect(("127.0.0.1", old_port)).is_err(),
            "T073 old Host listener must be closed before fresh Host startup"
        );
        assert_eq!(value["terminal"]["liveInstances"], 0);
        assert_eq!(value["terminal"]["liveContextHandles"], 0);
        assert_eq!(value["terminal"]["liveGenerationHandles"], 0);
        assert_eq!(value["terminal"]["liveIsolateHandles"], 0);
        assert_eq!(value["terminal"]["unjoinedActorThreads"], 0);
        assert_eq!(value["runtime"]["fibers"], 1);
        assert_eq!(value["runtime"]["services"], 0);
        value
    });
    let settings_profile_dir = verify_profile.then(|| {
        std::env::var_os("CORDIS_T073_PROFILE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| runtime.path().join("profile"))
    });
    let restart_composed_rows = restart_read.then(|| {
        let profile_dir = settings_profile_dir.as_ref().unwrap();
        let node = std::env::var_os("CORDIS_T067_NODE").unwrap_or_else(|| "node".into());
        let app_boot = deno_core::ModuleSpecifier::from_file_path(
            upstream.join("packages/boot/app-boot/lib/index.js"),
        )
        .expect("T073 app-boot entry URL");
        let compose = Command::new(node)
            .arg("--input-type=module")
            .arg("-e")
            .arg(format!(
                "import {{composeEntries,loadProfileDirectory}} from {}; const loaded=loadProfileDirectory('dsh',process.argv[1],process.argv[2]); process.stdout.write(JSON.stringify(composeEntries([...loaded.layers.map(layer=>layer.patches),loaded.patches])));",
                serde_json::to_string(app_boot.as_str()).unwrap(),
            ))
            .arg(profile_dir)
            .arg(upstream.join("package.json"))
            .output()
            .expect("T073 fresh official profile composition process");
        assert!(
            compose.status.success(),
            "T073 official profile composition failed: {}",
            String::from_utf8_lossy(&compose.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&compose.stdout)
            .expect("T073 composed profile rows")
    });
    let domain = V8CompatibilityDomainId::new("acceptance/t067-static-client").unwrap();
    let pty_addon = cordis_dsh_host::dsh_pty::resolve_spec(&upstream).unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_dsh_host_domain(
            domain.clone(),
            [(
                "@deepseek-ai/cordis".to_owned(),
                "cordis:host".parse().unwrap(),
            )]
            .into_iter()
            .collect(),
            Some(pty_addon),
        )
        .unwrap(),
    );
    let stage_inventory = verify_stage
        .then(|| fs::read(std::env::var_os("CORDIS_T082_VERIFIED_INVENTORY").unwrap()).unwrap());
    let source_inventory = stage_inventory.as_deref().unwrap_or(INVENTORY);
    let stage_authority = verify_stage.then(|| {
        let _report = fs::read(std::env::var_os("CORDIS_T082_VERIFIED_REPORT").unwrap()).unwrap();
        let _inventory: serde_json::Value = serde_json::from_slice(source_inventory).unwrap();
        json!({
            "inventoryAuthority": std::env::var("CORDIS_DSH_INVENTORY_AUTHORITY")
                .unwrap_or_else(|_| "historical".into()),
        })
    });
    let profile_inventory;
    let inventory = if verify_profile {
        let mut inventory: serde_json::Value = serde_json::from_slice(source_inventory).unwrap();
        for id in ["config-editor", "settings"] {
            let entry = inventory["entries"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|entry| entry["id"] == id)
                .expect("T071 profile contains the official Settings host occurrence");
            entry["enablement"] = json!("enabled");
            entry["disabled"] = json!(false);
        }
        if let Some(rows) = &restart_composed_rows {
            let configs = rows
                .as_array()
                .expect("T073 composed profile root")
                .iter()
                .filter_map(|row| Some((row["id"].as_str()?, row.get("config")?.clone())))
                .collect::<BTreeMap<_, _>>();
            for entry in inventory["entries"].as_array_mut().unwrap() {
                if let Some(config) = entry["id"].as_str().and_then(|id| configs.get(id)) {
                    entry["config"] = config.clone();
                }
            }
        }
        let entry = inventory["entries"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|entry| entry["id"] == "ui-settings-general")
            .expect("T071 profile contains the official General settings occurrence");
        entry["config"] = json!({ "welcomeNoticeVersion": "2026-09-28.1" });
        if verify_sessions {
            let entry = inventory["entries"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|entry| entry["id"] == "agent-default-model")
                .expect("T074 profile contains the official default-model occurrence");
            entry["config"] = json!({ "provider": "t074", "model": "t074" });
        }
        if verify_workspace_files || verify_terminal_shell {
            for (id, config) in [
                (
                    "working-directory",
                    json!({ "defaultDirectory": runtime.path() }),
                ),
                (
                    "sandbox-policy",
                    json!({ "mode": "workspace-write", "workspaceRoot": runtime.path() }),
                ),
                (
                    "workspace-controller",
                    json!({ "documentsDirectory": runtime.path() }),
                ),
                (
                    "terminal-controller",
                    json!({
                        "shell": { "path": "bash", "name": "bash", "args": ["--noprofile", "--norc"] },
                        "shellCandidates": ["bash"],
                    }),
                ),
            ] {
                let entry = inventory["entries"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|entry| entry["id"] == id)
                    .unwrap_or_else(|| panic!("T077 profile contains {id}"));
                entry["config"] = config;
            }
            if verify_file_transfer {
                let entry = inventory["entries"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|entry| entry["id"] == "attachment-local")
                    .expect("T078 profile contains attachment-local");
                entry["config"] = json!({ "dshHome": runtime.path() });
            }
        }
        profile_inventory = serde_json::to_vec(&inventory).unwrap();
        profile_inventory.as_slice()
    } else {
        source_inventory
    };
    let composition =
        DshWebComposition::prepare(&upstream, inventory, domain.clone(), executor.clone()).unwrap();
    let stage_packages = verify_stage.then(|| {
        composition
            .rows()
            .iter()
            .map(|row| (row.id().to_owned(), row.package().to_owned()))
            .collect::<BTreeMap<_, _>>()
    });
    if verify_workspace_files {
        assert_eq!(
            composition
                .rows()
                .iter()
                .find(|row| row.id() == "workspace-controller")
                .and_then(|row| row.config())
                .and_then(|config| config["documentsDirectory"].as_str()),
            runtime.path().to_str(),
            "T077 workspace-controller must receive the fixture documents directory",
        );
    }
    let root = Context::new();
    let base_url = deno_core::ModuleSpecifier::from_file_path(
        upstream.join("packages/bundle/web-app/package.json"),
    )
    .expect("DSH Web bundle manifest path")
    .to_string();
    let loader_entries = composition
        .rows()
        .iter()
        .map(|row| {
            let module_url =
                deno_core::ModuleSpecifier::from_file_path(upstream.join(row.entrypoint()))
                    .expect("DSH module path")
                    .to_string();
            V8LoaderCatalogEntry::new(row.module(), &base_url, module_url)
                .with_id(row.id())
                .with_disabled(row.disabled().clone())
        })
        .collect();
    let mut environment = serde_json::Map::new();
    include!("part_08.rs");
    let settings_mount_path = verify_profile.then(|| {
        if let Some(rows) = &restart_composed_rows {
            let path = runtime.path().join("t073-composed-profile.yml");
            fs::write(
                &path,
                serde_json::to_vec_pretty(rows).expect("T073 composed profile JSON"),
            )
            .expect("T073 write composed profile mount");
            path
        } else {
            settings_profile_dir.as_ref().unwrap().join("profile.yml")
        }
    });
    let managed_bridge = V8ManagedLoaderBridge::default();
    let loader_plugin = ForeignPlugin::new("environment/loader-catalog", executor.clone());
    let loader_definition = Plugin::prepare(
        &loader_plugin,
        if verify_managed {
            let loader_module = deno_core::ModuleSpecifier::from_file_path(
                upstream.join("vendor/loader/lib/index.js"),
            )
            .expect("official Loader module path")
            .to_string();
            V8GuestConfig::managed_loader_catalog_provider(
                domain.clone(),
                loader_entries,
                environment,
                managed_bridge.clone(),
                vec![V8LoaderBuiltinEntry::new("group", loader_module, "Group")],
            )
        } else {
            V8GuestConfig::loader_catalog_provider(domain.clone(), loader_entries, environment)
        },
    )
    .unwrap();
    let loader = root
        .spawn(PreparedPlugin::from_input(loader_plugin, loader_definition))
        .await
        .unwrap();
    let cmdline_plugin = ForeignPlugin::new("environment/cmdline", executor.clone());
    let cmdline_definition = Plugin::prepare(
        &cmdline_plugin,
        V8GuestConfig::cmdline_provider(
            domain.clone(),
            vec![
                "--host".into(),
                "127.0.0.1".into(),
                "--port".into(),
                "0".into(),
                "--no-open".into(),
            ],
        ),
    )
    .unwrap();
    let cmdline = root
        .spawn(PreparedPlugin::from_input(
            cmdline_plugin,
            cmdline_definition,
        ))
        .await
        .unwrap();
    assert_eq!(loader.state(), FiberState::Active);
    assert_eq!(cmdline.state(), FiberState::Active);
    if verify_profile {
        let activation = executor
            .call_service_json(&loader, "loader", "activateEnvironment", Vec::new())
            .await
            .expect("T072 stage profile: publish profile context before managed load");
        assert_eq!(activation["activated"], json!(["profileContext"]));
    }

    // Check the parked actor before loading client-hmr, whose artifact-watch
    // interval legitimately wakes the Node loop even with no Host commands.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let idle_wakes = executor.snapshot().node_event_loop_wakes();
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        executor.snapshot().node_event_loop_wakes(),
        idle_wakes,
        "command-idle Node runtime must wait on readiness rather than poll"
    );
    let before = owned_loopback_listeners();
    let mut admitted = Vec::<(String, FiberHandle)>::new();
    let mut profile_mount = None;
    let mut managed = None;
    let mut managed_ids = None;
    let mut managed_theme_fiber_id = None;
    let mut stage_restart = None;
    include!("part_04.rs");
    let listeners = owned_loopback_listeners();
    let mut started = listeners
        .iter()
        .filter(|(inode, _)| !before.contains_key(inode));
    let (&listener_inode, &port) = started.next().expect("official WebServer listener");
    assert!(
        started.next().is_none(),
        "unexpected additional Web listener"
    );
    let missing = request(port, "GET", "missing");
    assert!(String::from_utf8_lossy(response_parts(&missing).0).starts_with("HTTP/1.1 404"));
    let upgrade = "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";
    let wrong_host =
        request_to_authority(port, "wrong-host.invalid", "GET", "api/remote.mux", upgrade);
    assert!(
        String::from_utf8_lossy(response_parts(&wrong_host).0).starts_with("HTTP/1.1 403"),
        "T068 stage host-refusal: original Host fence must reject an untrusted authority"
    );
    let wrong_origin = request_with_headers(
        port,
        "GET",
        "api/remote.mux",
        &format!("Origin: https://wrong-origin.invalid\r\n{upgrade}"),
    );
    assert!(
        String::from_utf8_lossy(response_parts(&wrong_origin).0).starts_with("HTTP/1.1 403"),
        "T068 stage origin-refusal: matching-site request with a foreign Origin must be rejected"
    );
    let cross_site = request_with_headers(
        port,
        "GET",
        "api/remote.mux",
        &format!("Origin: http://127.0.0.1:{port}\r\nSec-Fetch-Site: cross-site\r\n{upgrade}"),
    );
    assert!(
        String::from_utf8_lossy(response_parts(&cross_site).0).starts_with("HTTP/1.1 403"),
        "T068 stage trust-refusal: original Host/Origin fence must reject cross-site WebSocket"
    );
    let graph = executor
        .call_service_json(&cmdline, "clientModules", "graph", Vec::new())
        .await
        .unwrap();
    if !verify_profile {
        // Historical evidence captured ec6c0bbce2f8. Compare this run
        // with Node on the same files because DSH hashes their timestamps.
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let node = std::env::var_os("CORDIS_T067_NODE").unwrap_or_else(|| "node".into());
        let reference = Command::new(node)
            .arg(manifest.join("scripts/t066-node-catalog.mjs"))
            .arg(&upstream)
            .arg(manifest.join("../../docs/research/cordis-rs/dsh-web-inventory.json"))
            .output()
            .expect("run the Node catalog oracle");
        assert!(
            reference.status.success(),
            "Node catalog oracle failed: {}",
            String::from_utf8_lossy(&reference.stderr)
        );
        let expected: serde_json::Value =
            serde_json::from_slice(&reference.stdout).expect("Node catalog graph");
        assert_eq!(graph, expected, "same-input Node boot graph");
        assert_eq!(graph["entries"].as_array().unwrap().len(), 73);
        assert_eq!(graph["batches"].as_array().unwrap().len(), 3);
    }
    include!("part_09.rs");
    let auth_url = runtime.path().join("authenticated-url");
    let observer = spawn_package(
        &root,
        &executor,
        &domain,
        "t067/connection-observer",
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/scenarios/t067-browser-url"),
        json!({"outputPath": auth_url.to_string_lossy()}),
    )
    .await;
    assert_eq!(observer.state(), FiberState::Active);
    if verify_event_reconnect {
        let trigger = spawn_package(
            &root,
            &executor,
            &domain,
            "t070/event-trigger",
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/scenarios/t070-event-trigger"),
            json!({}),
        )
        .await;
        assert_eq!(trigger.state(), FiberState::Active);
    }
    let authenticated_url = fs::read_to_string(&auth_url).expect("official authenticated URL");
    assert!(authenticated_url.starts_with(&format!("http://127.0.0.1:{port}/?token=")));
    if let Some(previous) = &previous_restart {
        assert_ne!(
            (
                previous["processId"].as_u64(),
                previous["processStartTicks"].as_u64(),
            ),
            (
                Some(u64::from(std::process::id())),
                Some(process_start_ticks()),
            ),
            "T073 fresh Host must be a distinct OS process generation"
        );
    }
    let chromium = std::env::var_os("CORDIS_T067_CHROMIUM")
        .expect("CORDIS_T067_CHROMIUM points to a Chromium executable");
    let node = std::env::var_os("CORDIS_T067_NODE").unwrap_or_else(|| "node".into());
    let timeout_probe_pid = runtime.path().join("timeout-probe-child-pid");
    let mut timeout_probe = Command::new(&node);
    timeout_probe
        .arg("-e")
        .arg(r#"const {fork} = require('node:child_process');
const {renameSync, writeFileSync} = require('node:fs');
const child = fork(process.execPath, [], {
  execArgv: ['-e', "process.on('SIGTERM', () => {}); setInterval(() => {}, 1000); process.send('ready')"],
  stdio: ['ignore', 'ignore', 'ignore', 'ipc'],
});
child.once('message', () => {
  const path = process.argv[1];
  writeFileSync(path + '.pending', String(child.pid));
  renameSync(path + '.pending', path);
});
setInterval(() => {}, 1000);"#)
        .arg(&timeout_probe_pid);
    assert!(
        run_owned_process(
            timeout_probe,
            Duration::from_millis(500),
            true,
            Some(&timeout_probe_pid)
        )
        .expect_err("T068 timeout probe must enter owned process cleanup")
        .contains("timed out and was reaped"),
        "T068 stage process-timeout: owned process group must reach a joined terminal state"
    );
    let timeout_probe_child = fs::read_to_string(&timeout_probe_pid)
        .expect("T068 timeout probe must publish its owned descendant")
        .parse::<u32>()
        .expect("T068 timeout probe descendant PID");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while process_is_live(timeout_probe_child) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !process_is_live(timeout_probe_child),
        "T068 stage process-timeout: descendant survived owned process-group cleanup"
    );
    fs::remove_file(timeout_probe_pid).expect("remove T068 timeout probe receipt");
    let stop_load = Arc::new(AtomicBool::new(false));
    let completed_commands = Arc::new(AtomicUsize::new(0));
    let load_executor = executor.clone();
    let load_caller = cmdline.clone();
    let load_stop = stop_load.clone();
    let load_completed = completed_commands.clone();
    let command_load = (!verify_managed).then(|| {
        tokio::spawn(async move {
            while !load_stop.load(Ordering::Acquire) {
                let graph = load_executor
                    .call_service_json(&load_caller, "clientModules", "graph", Vec::new())
                    .await
                    .expect("sustained actor command must complete");
                assert!(graph["rev"].is_string());
                load_completed.fetch_add(1, Ordering::Release);
            }
        })
    });
    if command_load.is_some() {
        tokio::time::timeout(Duration::from_secs(10), async {
            while completed_commands.load(Ordering::Acquire) < 16 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("sustained command load must begin before delayed browser request");
    }

    let netlog = runtime.path().join("chromium-netlog.json");
    let profile = runtime.path().join("chromium-profile");
    let mut browser = Command::new(&node);
    browser
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/t068-browser.mjs"))
        .arg(chromium)
        .arg(&auth_url)
        .arg(&profile)
        .arg(&netlog)
        .env(
            "CORDIS_T068_MANAGED",
            if verify_managed { "1" } else { "0" },
        );
    if verify_event_reconnect {
        browser.arg("--event-reconnect");
    } else if settings_mutation_expected {
        browser.arg("--settings-mutate");
    } else if verify_settings {
        browser.arg("--settings-read");
    } else if verify_workspace_files {
        browser.arg(if verify_file_transfer {
            "--file-transfer"
        } else {
            "--workspace-files"
        });
        browser.env(
            "CORDIS_T077_WORKSPACE_ROOT",
            runtime.path().join("deepseek-harness/default-workspace"),
        );
        if verify_file_transfer {
            browser.env(
                "CORDIS_T078_UPLOAD_SOURCE",
                runtime.path().join("t078-upload.bin"),
            );
            browser.env(
                "CORDIS_T078_DOWNLOAD_DIR",
                runtime.path().join("t078-downloads"),
            );
            browser.env("CORDIS_T078_DSH_HOME", runtime.path());
            browser.env("CORDIS_T078_HOST_PID", std::process::id().to_string());
        }
    } else if verify_terminal_shell {
        browser.arg(if verify_plugin_lazy {
            "--plugin-lazy"
        } else {
            "--terminal-shell"
        });
        browser.env(
            "CORDIS_T077_WORKSPACE_ROOT",
            runtime.path().join("deepseek-harness/default-workspace"),
        );
    } else if verify_interaction {
        browser.arg("--interaction");
    } else if verify_prompt_receipt {
        browser.arg("--prompt-receipt");
    } else if verify_sessions {
        browser.arg("--sessions");
    }
    let result_file = runtime.path().join("t071-browser-result.json");
    if verify_settings {
        browser.env("CORDIS_T071_RESULT_FILE", &result_file);
    }
    let browser_result_path = result_file.clone();
    let browser = tokio::task::spawn_blocking(move || {
        if verify_settings {
            run_settings_browser(browser, &browser_result_path, Duration::from_secs(45))
        } else {
            run_owned_process(
                browser,
                Duration::from_secs(if verify_interaction { 75 } else { 45 }),
                true,
                None,
            )
        }
    });
    let browser = browser.await.expect("join owned browser task");
    stop_load.store(true, Ordering::Release);
    if let Some(command_load) = command_load {
        command_load.await.expect("sustained command task joins");
        assert!(
            completed_commands.load(Ordering::Acquire) >= 32,
            "actor command stream must keep progressing while Chromium waits on Node readiness"
        );
    } else {
        let post_mutation_graph = tokio::time::timeout(
            Duration::from_secs(10),
            executor.call_service_json(&cmdline, "clientModules", "graph", Vec::new()),
        )
        .await
        .expect("managed mutation must leave the actor command stream responsive")
        .expect("post-mutation actor command succeeds");
        assert_eq!(post_mutation_graph["rev"], graph["rev"]);
    }
    let browser = browser.expect("T068 stage browser-session: bounded owned process completion");
    if !browser.status.success()
        && let Some((load, catalog, restart_id, ids, packages)) = stage_restart.as_ref()
    {
        let mut stage = restart_stage_composition(
            &executor,
            load,
            catalog,
            restart_id,
            ids,
            packages,
            source_inventory,
        )
        .await;
        stage.as_object_mut().unwrap().extend(
            stage_authority
                .as_ref()
                .unwrap()
                .as_object()
                .unwrap()
                .clone(),
        );
        stage["browser"] = json!({ "passed": false, "exitCode": browser.status.code() });
        finish_graph(
            &root,
            &executor,
            managed.take(),
            profile_mount.clone(),
            loader.id(),
            (listener_inode, port),
            Some(stage),
        )
        .await;
    }
    assert!(
        browser.status.success(),
        "Chromium failed with {}",
        browser.status
    );
    let browser_status = browser.status;
    let browser_result = if verify_settings {
        fs::read(&result_file).expect("T071 browser result file")
    } else {
        browser.stdout
    };
    let browser: serde_json::Value =
        serde_json::from_slice(&browser_result).expect("Chromium result JSON");
    include!("part_05.rs");
    let selected_preference = verify_settings.then(|| {
        if settings_mutation_expected {
            browser["settingsUi"]["mutation"]["current"]["value"]["preference"]
                .as_str()
                .expect("T072 selected preference")
                .to_owned()
        } else {
            browser["settingsUi"]["evidence"]["namespace"]["value"]["preference"]
                .as_str()
                .expect("T071 rendered preference")
                .to_owned()
        }
    });
    include!("part_06.rs");
    let stage_composition = if let Some((load, catalog, restart_id, ids, packages)) = stage_restart
    {
        let mut stage = restart_stage_composition(
            &executor,
            &load,
            &catalog,
            &restart_id,
            &ids,
            &packages,
            source_inventory,
        )
        .await;
        stage.as_object_mut().unwrap().extend(
            stage_authority
                .as_ref()
                .unwrap()
                .as_object()
                .unwrap()
                .clone(),
        );
        stage["browser"] = json!({
            "passed": browser_status.success(),
            "exitCode": browser_status.code(),
        });
        Some(stage)
    } else {
        None
    };
    let terminal = finish_graph(
        &root,
        &executor,
        managed,
        profile_mount,
        loader.id(),
        (listener_inode, port),
        stage_composition,
    )
    .await;
    include!("part_07.rs");
}
