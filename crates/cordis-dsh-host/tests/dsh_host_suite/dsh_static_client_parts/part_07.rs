{
    let terminal_receipt = json!({
        "muxClosed": browser["muxClosed"],
        "pageClosed": browser["pageClosed"],
        "instances": terminal.live_instances(),
        "contextHandles": terminal.live_context_handles(),
        "generationHandles": terminal.live_generation_handles(),
        "isolateHandles": terminal.live_isolate_handles(),
        "unjoinedThreads": terminal.unjoined_actor_threads(),
    });
    let mut strict_terminal_receipt = terminal_receipt.clone();
    strict_terminal_receipt["domainLedger"] = json!(terminal.terminal_domain_ledger());
    strict_terminal_receipt["cleanupError"] = json!(terminal.terminal_cleanup_error());
    if verify_workspace_files && let Some(receipt) = std::env::var_os("CORDIS_T077_RECEIPT") {
        fs::write(
            receipt,
            serde_json::to_vec_pretty(&json!({
                "schemaVersion": 1,
                "stage": "workspace-files",
                "sessionId": browser["workspaceUi"]["sessionId"],
                "officialUi": {
                    "filesPage": browser["workspaceUi"]["filesPage"]["page"],
                    "directory": browser["workspaceUi"]["directory"]["found"],
                    "textEntry": browser["workspaceUi"]["entries"]["text"],
                    "binaryEntry": browser["workspaceUi"]["entries"]["binary"],
                    "previewText": browser["workspaceUi"]["preview"]["text"],
                    "persistedAfterReload": browser["workspaceUi"]["reloaded"]["text"]
                        .as_str()
                        .is_some_and(|text| text.contains("T077 workspace text after reload")
                            && !text.contains("T077 workspace text\nsecond line")),
                    "reload": {
                        "request": browser["workspaceUi"]["reloaded"]["request"],
                        "response": browser["workspaceUi"]["reloaded"]["response"],
                    },
                },
                "rpc": browser["workspaceUi"]["rpc"],
                "terminal": terminal_receipt,
            }))
            .expect("T077 receipt JSON"),
        )
        .expect("write T077 acceptance receipt");
    }
    if verify_file_transfer && let Some(receipt) = std::env::var_os("CORDIS_T078_RECEIPT") {
        fs::write(
            receipt,
            serde_json::to_vec_pretty(&json!({
                "schemaVersion": 1,
                "stage": "file-transfer",
                "sessionId": browser["workspaceUi"]["sessionId"],
                "transfer": browser["workspaceUi"]["transfer"],
                "rpcFailures": {
                    "missing": browser["workspaceUi"]["rpc"]["missing"],
                    "unreadable": browser["workspaceUi"]["rpc"]["unreadable"],
                },
                "terminal": terminal_receipt,
            }))
            .expect("T078 receipt JSON"),
        )
        .expect("write T078 acceptance receipt");
    }
    if verify_terminal_shell && let Some(receipt) = std::env::var_os("CORDIS_T079_RECEIPT") {
        fs::write(
            receipt,
            serde_json::to_vec_pretty(&json!({
                "schemaVersion": 1,
                "stage": "terminal-shell",
                "nodeVersion": browser["nodeVersion"],
                "sessionId": browser["terminalUi"]["sessionId"],
                "terminalUi": browser["terminalUi"],
                "terminal": strict_terminal_receipt,
            }))
            .expect("T079 receipt JSON"),
        )
        .expect("write T079 acceptance receipt");
    }
    if verify_plugin_lazy && let Some(receipt) = std::env::var_os("CORDIS_T080_RECEIPT") {
        fs::write(
            receipt,
            serde_json::to_vec_pretty(&json!({
                "schemaVersion": 1,
                "stage": "plugin-lazy",
                "sessionId": browser["terminalUi"]["sessionId"],
                "pluginUi": browser["pluginUi"],
                "terminalUi": {
                    "sessionId": browser["terminalUi"]["sessionId"],
                    "output": browser["terminalUi"]["output"],
                    "ended": browser["terminalUi"]["ended"],
                    "streamClosed": browser["terminalUi"]["streamClosed"],
                },
                "terminal": strict_terminal_receipt,
            }))
            .expect("T080 receipt JSON"),
        )
        .expect("write T080 acceptance receipt");
    }
    if verify_interaction && let Some(receipt) = std::env::var_os("CORDIS_T081_RECEIPT") {
        fs::write(
            receipt,
            serde_json::to_vec_pretty(&json!({
                "schemaVersion": 1,
                "stage": "interaction",
                "interactionUi": browser["interactionUi"],
                "terminal": strict_terminal_receipt,
            }))
            .expect("T081 receipt JSON"),
        )
        .expect("write T081 acceptance receipt");
    }
    if verify_sessions {
        if let Some(receipt) = std::env::var_os("CORDIS_T074_RECEIPT") {
            fs::write(
                receipt,
                serde_json::to_vec_pretty(&json!({
                    "schemaVersion": 1,
                    "milestones": {
                        "session-create": browser["sessionUi"]["create"]["body"]["result"]["ok"],
                        "prompt": browser["sessionUi"]["prompt"]["body"]["result"]["ok"],
                        "user": browser["sessionUi"]["rendered"]["prompt"],
                        "stream": browser["sessionUi"]["stream"]["promptObserved"] == true
                            && has_id(&browser["sessionUi"]["stream"]["promptRpcId"])
                            && has_id(&browser["sessionUi"]["stream"]["socketRequestId"])
                            && has_id(&browser["sessionUi"]["stream"]["streamId"])
                            && browser["sessionUi"]["stream"]["decoyRejected"] == true
                            && browser["sessionUi"]["stream"]["deltas"] == json!(["T074 ", "model reply"])
                            && browser["sessionUi"]["stream"]["usage"] == json!({ "inputTokens": 7, "outputTokens": 4, "totalTokens": 11 })
                            && browser["sessionUi"]["stream"]["finish"] == json!({ "kind": "stop" }),
                        "reply": browser["sessionUi"]["rendered"]["reply"],
                        "history": browser["sessionUi"]["history"]["prompt"] == true
                            && browser["sessionUi"]["history"]["reply"] == true,
                        "tree": browser["sessionUi"]["list"]["sessionId"]
                            == browser["sessionUi"]["sessionId"],
                        "mux-close": browser["muxClosed"],
                        "page-close": browser["pageClosed"],
                        "terminal-zero": terminal.live_instances() == 0
                            && terminal.live_context_handles() == 0
                            && terminal.live_generation_handles() == 0
                            && terminal.live_isolate_handles() == 0
                            && terminal.unjoined_actor_threads() == 0,
                    }
                }))
                .expect("T074 receipt JSON"),
            )
            .expect("write T074 acceptance receipt");
        }
        if let Some(receipt) = std::env::var_os("CORDIS_T075_RECEIPT") {
            fs::write(
                receipt,
                serde_json::to_vec_pretty(&json!({
                    "schemaVersion": 1,
                    "stage": "prompt-receipt",
                    "sessionId": browser["sessionUi"]["sessionId"],
                    "requestId": browser["sessionUi"]["stream"]["promptRpcId"],
                    "receipt": {
                        "accepted": browser["sessionUi"]["prompt"]["body"]["result"]["value"]["accepted"],
                    },
                    "durableUser": {
                        "requestId": browser["sessionUi"]["stream"]["durablePromptRpcId"],
                        "rendered": browser["sessionUi"]["rendered"]["prompt"],
                        "persistedAfterReload": browser["sessionUi"]["history"]["prompt"],
                    },
                    "assistantReplyObserved": browser["sessionUi"]["rendered"]["reply"],
                    "terminal": terminal_receipt,
                }))
                .expect("T075 receipt JSON"),
            )
            .expect("write T075 acceptance receipt");
        }
        if let Some(receipt) = std::env::var_os("CORDIS_T076_RECEIPT") {
            fs::write(
                receipt,
                serde_json::to_vec_pretty(&json!({
                    "schemaVersion": 1,
                    "stage": "streamed-assistant-reply",
                    "sessionId": browser["sessionUi"]["sessionId"],
                    "requestId": browser["sessionUi"]["stream"]["promptRpcId"],
                    "mux": {
                        "socketRequestId": browser["sessionUi"]["stream"]["socketRequestId"],
                        "streamId": browser["sessionUi"]["stream"]["streamId"],
                        "promptObserved": browser["sessionUi"]["stream"]["promptObserved"],
                        "selectorIdentity": browser["sessionUi"]["stream"]["selectorIdentity"],
                        "candidateDecoyCount": browser["sessionUi"]["stream"]["candidateDecoyCount"],
                        "selectedDecoyCount": browser["sessionUi"]["stream"]["selectedDecoyCount"],
                        "decoyRejected": browser["sessionUi"]["stream"]["decoyRejected"],
                    },
                    "stream": {
                        "deltas": browser["sessionUi"]["stream"]["deltas"],
                        "usage": browser["sessionUi"]["stream"]["usage"],
                        "finish": browser["sessionUi"]["stream"]["finish"],
                    },
                    "durableAssistant": {
                        "messageCount": browser["sessionUi"]["stream"]["assistantMessageCount"],
                        "renderCount": browser["sessionUi"]["rendered"]["replyCount"],
                        "reloadCount": browser["sessionUi"]["history"]["replyCount"],
                    },
                    "terminal": terminal_receipt,
                }))
                .expect("T076 receipt JSON"),
            )
            .expect("write T076 acceptance receipt");
        }
    }
    if let Some(phase) = &restart_phase {
        eprintln!(
            "T073 {phase} pid={} start_ticks={} port={port} preference={} terminal=closed instances=0 context_handles=0 generation_handles=0 isolate_handles=0 unjoined_threads=0",
            std::process::id(),
            process_start_ticks(),
            selected_preference
                .as_deref()
                .expect("T073 selected preference"),
        );
    }
    if verify_host_restart && !restart_read {
        let receipt = restart_receipt
            .as_ref()
            .expect("CORDIS_T073_RECEIPT for restart write phase");
        if let Some(parent) = receipt.parent() {
            fs::create_dir_all(parent).expect("create T073 receipt directory");
        }
        fs::write(
            receipt,
            serde_json::to_vec_pretty(&json!({
                "processId": std::process::id(),
                "processStartTicks": process_start_ticks(),
                "listenerPort": port,
                "selectedPreference": selected_preference.expect("T073 selected preference"),
                "runtime": {
                    "fibers": root.runtime_snapshot().fibers().len(),
                    "services": root.runtime_snapshot().services().len(),
                },
                "terminal": {
                    "liveInstances": terminal.live_instances(),
                    "liveContextHandles": terminal.live_context_handles(),
                    "liveGenerationHandles": terminal.live_generation_handles(),
                    "liveIsolateHandles": terminal.live_isolate_handles(),
                    "unjoinedActorThreads": terminal.unjoined_actor_threads(),
                },
            }))
            .expect("T073 terminal receipt JSON"),
        )
        .expect("write T073 terminal receipt");
    }
}
