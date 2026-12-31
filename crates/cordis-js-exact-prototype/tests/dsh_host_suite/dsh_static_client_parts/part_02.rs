
async fn shutdown_graph(
    root: &Context,
    executor: &V8ActorExecutor,
    managed: Option<cordis_loader::ManagedLoad>,
    mount: Option<cordis_core::FiberId>,
    loader: cordis_core::FiberId,
) -> cordis_js_exact_prototype::V8ActorSnapshot {
    eprintln!("DSH acceptance terminal: core-dispose begin");
    let mut failures = Vec::new();
    let disposal = cordis_core::__internal::dispose_fiber_graph_with_outcomes_after(root, async {
        match executor.drain_foreground_effects(mount, Some(loader)).await {
            Ok(outcomes) => failures.extend(outcomes),
            Err(error) => failures.push(format!("guest Core effect drain: {error}")),
        }
    });
    match tokio::time::timeout(Duration::from_secs(30), disposal).await {
        Ok(Ok(outcomes)) if !outcomes.is_empty() => {
            failures.push(format!("Core graph cleanup: {outcomes:?}"));
        }
        Ok(Err(error)) => failures.push(format!("Core graph disposal: {error}")),
        Ok(Ok(_)) => {}
        Err(_) => {
            let remaining = root
                .runtime_snapshot()
                .fibers()
                .iter()
                .filter(|fiber| fiber.state() != FiberState::Disposed)
                .map(|fiber| format!("{}:{:?}", fiber.name(), fiber.state()))
                .collect::<Vec<_>>();
            panic!("DSH Fiber graph disposal timed out: {remaining:?}");
        }
    }
    eprintln!("DSH acceptance terminal: core-dispose complete");
    if let Some(managed) = managed {
        eprintln!("DSH acceptance terminal: managed-dispose begin");
        if let Err(error) = managed.dispose().await {
            failures.push(format!("managed disposal: {error}"));
        }
        eprintln!("DSH acceptance terminal: managed-dispose complete");
    }
    eprintln!("DSH acceptance terminal: actor-shutdown begin");
    if let Err(error) = executor.shutdown().await {
        failures.push(format!("actor shutdown: {error}"));
    }
    eprintln!("DSH acceptance terminal: actor-shutdown complete");
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
    let terminal = executor.snapshot();
    if let Some(error) = terminal.terminal_cleanup_error() {
        failures.push(format!("actor terminal cleanup: {error}"));
    }
    assert!(failures.is_empty(), "DSH shutdown failures: {failures:?}");
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_context_handles(), 0);
    assert_eq!(terminal.live_generation_handles(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
    terminal
}

async fn finish_graph(
    root: &Context,
    executor: &V8ActorExecutor,
    managed: Option<cordis_loader::ManagedLoad>,
    mount: Option<cordis_core::FiberId>,
    loader: cordis_core::FiberId,
    (listener_inode, port): (u64, u16),
    stage_composition: Option<serde_json::Value>,
) -> cordis_js_exact_prototype::V8ActorSnapshot {
    let terminal = shutdown_graph(root, executor, managed, mount, loader).await;
    assert!(!owned_loopback_listeners().contains_key(&listener_inode));
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
    if let Some(mut stage) = stage_composition {
        let receipt = std::env::var_os("CORDIS_T082_COMPOSITION_RECEIPT")
            .expect("CORDIS_T082_COMPOSITION_RECEIPT");
        stage["shutdown"] = json!({
            "coreFibers": root.runtime_snapshot().fibers().len(),
            "coreServices": root.runtime_snapshot().services().len(),
            "actor": {
                "domains": terminal.live_domains(),
                "instances": terminal.live_instances(),
                "contextHandles": terminal.live_context_handles(),
                "generationHandles": terminal.live_generation_handles(),
                "isolateHandles": terminal.live_isolate_handles(),
                "unjoinedThreads": terminal.unjoined_actor_threads(),
            },
            "preDropDomainLedger": terminal.terminal_domain_ledger(),
            "cleanupError": terminal.terminal_cleanup_error(),
        });
        fs::write(receipt, serde_json::to_vec_pretty(&stage).unwrap())
            .expect("write T082 composition receipt");
    }
    terminal
}
