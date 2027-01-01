{
    assert_eq!(browser["bootRev"], graph["rev"]);
    assert_eq!(
        browser["entryCount"],
        graph["entries"].as_array().unwrap().len()
    );
    assert_eq!(
        browser["batchCount"],
        graph["batches"].as_array().unwrap().len()
    );
    assert_eq!(browser["loaderMode"], "live");
    if verify_managed {
        assert_eq!(browser["bootSurface"], false);
        assert!(!browser["rootText"].as_str().unwrap().is_empty());
    } else {
        assert_eq!(browser["bootSurface"], true);
        assert!(browser["rootText"].as_str().unwrap().contains("HARNESS"));
    }
    assert_eq!(browser["anonymousStatus"], 401);
    assert_eq!(browser["anonymousRpc"]["status"], 401);
    assert_eq!(browser["anonymousRpc"]["body"], "unauthorized");
    assert_eq!(browser["loginRedirectObserved"], true);
    assert_eq!(browser["cleanLocation"], true);
    assert_eq!(browser["authCookie"]["httpOnly"], true);
    assert_eq!(browser["authCookie"]["sameSite"], "Strict");
    assert_eq!(browser["authCookie"]["path"], "/");
    assert_eq!(browser["authCookie"]["domain"], "127.0.0.1");
    assert_eq!(browser["authCookie"]["secure"], false);
    assert_eq!(browser["muxHandshakeStatus"], 101);
    if !verify_settings {
        assert_eq!(browser["remote"]["inventory"]["status"], 200);
        assert_eq!(browser["remote"]["inventory"]["body"]["result"]["ok"], true);
        let inventory_entries =
            browser["remote"]["inventory"]["body"]["result"]["value"]["entries"]
                .as_array()
                .expect("pluginInventory/list returns its original entries array");
        assert!(inventory_entries.len() >= 150);
        assert!(
            inventory_entries
                .iter()
                .any(|entry| { entry["moduleName"] == "@deepseek-ai/dsh-host-plugin-inventory" })
        );
        assert_eq!(browser["remote"]["invalidArguments"]["status"], 200);
        assert_eq!(
            browser["remote"]["invalidArguments"]["body"]["result"]["error"]["code"],
            "gateway/arguments-invalid"
        );
        assert_eq!(browser["remote"]["missingMethod"]["status"], 404);
        assert_eq!(browser["remote"]["missingMethod"]["body"], "not found");
    }
    if verify_workspace_files {
        assert_eq!(browser["workspaceUi"]["create"]["status"], 200);
        assert_eq!(
            browser["workspaceUi"]["create"]["body"]["result"]["ok"],
            true
        );
        assert_eq!(browser["workspaceUi"]["filesPage"]["page"], true);
        assert_eq!(browser["workspaceUi"]["directory"]["found"], true);
        assert_eq!(browser["workspaceUi"]["entries"]["text"], "hello.txt");
        assert_eq!(browser["workspaceUi"]["entries"]["binary"], "binary.bin");
        assert!(
            browser["workspaceUi"]["preview"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("T077 workspace text"))
        );
        assert_eq!(browser["workspaceUi"]["rpc"]["textBytes"]["status"], 200);
        assert_eq!(
            browser["workspaceUi"]["rpc"]["textBytes"]["data"],
            json!([
                84, 48, 55, 55, 32, 119, 111, 114, 107, 115, 112, 97, 99, 101, 32, 116, 101, 120,
                116, 10, 115, 101, 99, 111, 110, 100, 32, 108, 105, 110, 101, 10
            ])
        );
        assert_eq!(browser["workspaceUi"]["rpc"]["binaryBytes"]["status"], 200);
        assert_eq!(
            browser["workspaceUi"]["rpc"]["binaryBytes"]["data"],
            json!([84, 48, 55, 55, 0, 98, 105, 110, 97, 114, 121, 255])
        );
        assert_eq!(
            browser["workspaceUi"]["rpc"]["missing"]["body"]["result"]["error"]["code"],
            "workspace-file/not-found"
        );
        assert_eq!(
            browser["workspaceUi"]["rpc"]["unreadable"]["body"]["result"]["error"]["code"],
            "workspace-file/not-text"
        );
        if verify_file_transfer {
            assert_eq!(
                browser["workspaceUi"]["transfer"]["upload"]["rendered"],
                true
            );
            assert_eq!(
                browser["workspaceUi"]["transfer"]["upload"]["response"]["ok"],
                true
            );
            assert_eq!(
                browser["workspaceUi"]["transfer"]["upload"]["storedBytes"],
                json!([84, 48, 55, 56, 0, 117, 112, 108, 111, 97, 100, 255, 128])
            );
            assert_eq!(
                browser["workspaceUi"]["transfer"]["download"]["name"],
                "binary.bin"
            );
            assert_eq!(
                browser["workspaceUi"]["transfer"]["download"]["bytes"],
                json!([84, 48, 55, 55, 0, 98, 105, 110, 97, 114, 121, 255])
            );
            assert_eq!(
                browser["workspaceUi"]["transfer"]["failure"]["filesAfterDownload"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
        } else {
            assert_eq!(browser["workspaceUi"]["reloaded"]["control"], true);
            assert_eq!(
                browser["workspaceUi"]["reloaded"]["request"]["method"],
                "workspaceFiles/read"
            );
            assert_eq!(
                browser["workspaceUi"]["reloaded"]["request"]["payload"]["args"]["workspaceFileScopeId"],
                browser["workspaceUi"]["sessionId"]
            );
            assert_eq!(
                browser["workspaceUi"]["reloaded"]["request"]["payload"]["args"]["path"],
                "t077-workspace/hello.txt"
            );
            assert_eq!(
                browser["workspaceUi"]["reloaded"]["response"]["rpcId"],
                browser["workspaceUi"]["reloaded"]["request"]["rpcId"]
            );
        }
    } else if verify_sessions && !verify_plugin_lazy && !verify_interaction {
        assert_eq!(browser["sessionUi"]["create"]["status"], 200);
        assert_eq!(browser["sessionUi"]["create"]["body"]["result"]["ok"], true);
        assert_eq!(browser["sessionUi"]["prompt"]["status"], 200);
        assert_eq!(browser["sessionUi"]["prompt"]["body"]["result"]["ok"], true);
        assert_eq!(
            browser["sessionUi"]["prompt"]["body"]["result"]["value"]["accepted"],
            true
        );
        assert_eq!(browser["sessionUi"]["rendered"]["prompt"], true);
        assert_eq!(browser["sessionUi"]["list"]["exists"], true);
        assert!(has_id(&browser["sessionUi"]["sessionId"]));
        assert_eq!(
            browser["sessionUi"]["list"]["sessionId"],
            browser["sessionUi"]["sessionId"]
        );
        assert_eq!(browser["sessionUi"]["stream"]["promptObserved"], true);
        assert!(has_id(&browser["sessionUi"]["stream"]["promptRpcId"]));
        assert_eq!(
            browser["sessionUi"]["stream"]["durablePromptRpcId"],
            browser["sessionUi"]["stream"]["promptRpcId"]
        );
        assert!(has_id(&browser["sessionUi"]["stream"]["streamId"]));
        assert_eq!(browser["sessionUi"]["stream"]["decoyRejected"], true);
        assert_eq!(
            browser["sessionUi"]["stream"]["selectorIdentity"],
            "received/same-socket/exact-session-stream/v1"
        );
        assert_eq!(browser["sessionUi"]["stream"]["candidateDecoyCount"], 1);
        assert_eq!(browser["sessionUi"]["stream"]["selectedDecoyCount"], 0);
        assert_eq!(browser["sessionUi"]["history"]["prompt"], true);
        assert!(
            browser["sessionUi"]["list"]["text"]
                .as_str()
                .is_some_and(|text| !text.is_empty())
        );
        if verify_session_reply {
            assert_eq!(browser["sessionUi"]["rendered"]["reply"], true);
            assert_eq!(browser["sessionUi"]["rendered"]["replyCount"], 1);
            assert_eq!(
                browser["sessionUi"]["stream"]["deltas"],
                json!(["T074 ", "model reply"])
            );
            assert_eq!(
                browser["sessionUi"]["stream"]["usage"],
                json!({
                    "inputTokens": 7, "outputTokens": 4, "totalTokens": 11
                })
            );
            assert_eq!(
                browser["sessionUi"]["stream"]["finish"],
                json!({ "kind": "stop" })
            );
            assert_eq!(browser["sessionUi"]["history"]["reply"], true);
            assert_eq!(browser["sessionUi"]["history"]["replyCount"], 1);
            assert_eq!(browser["sessionUi"]["stream"]["assistantMessageCount"], 1);
        }
        if verify_prompt_receipt {
            assert_eq!(browser["sessionUi"]["rendered"]["reply"], false);
            assert_eq!(browser["sessionUi"]["history"]["reply"], false);
        }
    }
    assert_eq!(browser["muxClosed"], true);
    assert_eq!(browser["pageClosed"], true);
}
