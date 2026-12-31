use super::*;

harness::cordis_test! {
async fn stale_generation_refuses_suspension_before_starting_guest_work() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let plugin = ForeignPlugin::new("consumer", Arc::new(Executor(captures.clone())));
    let input = Plugin::prepare(&plugin, ()).unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let observer = ForeignPlugin::new("event-observer", Arc::new(Executor(captures.clone())));
    let input = Plugin::prepare(&observer, ()).unwrap();
    let observer = root
        .spawn(PreparedPlugin::from_input(observer, input))
        .await
        .unwrap();
    let live = captures.0.lock()[1].clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let _listener = live
        .on_native_query::<Lookup, _, _>(ListenerOptions::default(), {
            let calls = calls.clone();
            move |value| {
                calls.fetch_add(1, Ordering::SeqCst);
                async move { Ok(Some(value)) }
            }
        })
        .unwrap();
    live.query_native::<Lookup>("positive-control".into())
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    for boundary in ["restart", "dispose"] {
        let stale = captures.0.lock()[if boundary == "restart" { 0 } else { 2 }].clone();
        if boundary == "restart" {
            fiber.restart().await.unwrap();
        } else {
            fiber.dispose().await.unwrap();
        }

        let error = match stale.suspend_portable_waterfall(
            lookup_contract(),
            cordis_core::event::Routing::Unscoped,
            Lookup::encode_args("must-not-start".into()).unwrap(),
        ) {
            Ok(_) => panic!("stale generation started a waterfall task"),
            Err(error) => error,
        };
        assert!(matches!(
            error,
            PortableWaterfallSuspensionError::StaleGeneration
        ));
        assert!(matches!(
            stale
                .query_portable(
                    lookup_contract(),
                    cordis_core::event::Routing::Unscoped,
                    Lookup::encode_args("must-not-dispatch".into()).unwrap(),
                )
                .await,
            Err(cordis_executor::PortableEventDispatchError::StaleGeneration)
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            root.runtime_snapshot().fibers().len(),
            if boundary == "restart" { 3 } else { 2 }
        );
        println!("T111 boundary={boundary} event=stale-generation");
    }
    observer.dispose().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

harness::cordis_test! {
async fn restart_joins_the_old_suspension_before_the_replacement_generation_runs() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["blocking-around", "consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let old = captures.0.lock()[1].clone();
    let entered = Arc::new(Notify::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let listener = Lookup::on_around(&captures.0.lock()[0], ListenerOptions::default(), {
        let entered = entered.clone();
        let cancelled = cancelled.clone();
        let release = release.clone();
        move |_, _| {
            let entered = entered.clone();
            let guard = BlockingCancellationProbe {
                entered: cancelled.clone(),
                release: release.clone(),
            };
            async move {
                entered.notify_one();
                let _guard = guard;
                pending::<Result<String, NativePortableEventError>>().await
            }
        }
    })
    .unwrap();
    let suspended = old
        .suspend_portable_waterfall(
            lookup_contract(),
            cordis_core::event::Routing::Unscoped,
            Lookup::encode_args("old".into()).unwrap(),
        )
        .unwrap();
    let old_call = tokio::spawn(suspended.suspend());
    entered.notified().await;
    old_call.abort();
    let _ = old_call.await;
    while !cancelled.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }
    {
        let mut restarting = std::pin::pin!(fibers[1].restart());
        let first_poll = poll_fn(|cx| std::task::Poll::Ready(restarting.as_mut().poll(cx))).await;
        {
            let (released, wake) = &*release;
            *released.lock() = true;
            wake.notify_all();
        }
        assert!(
            first_poll.is_pending(),
            "restart crossed the journal barrier before cancelled work joined"
        );
        restarting.await.unwrap();
    }
    assert!(cancelled.load(Ordering::SeqCst));
    assert!(listener.remove());

    let replacement = captures.0.lock().last().unwrap().clone();
    let tail = replacement
        .suspend_portable_waterfall(
            lookup_contract(),
            cordis_core::event::Routing::Unscoped,
            Lookup::encode_args("new".into()).unwrap(),
        )
        .unwrap()
        .suspend()
        .await
        .unwrap();
    let output = tail
        .resume(Ok(Lookup::encode_output("new-tail".into()).unwrap()))
        .await
        .unwrap();
    assert_eq!(Lookup::decode_output(output).unwrap(), "new-tail");

    for fiber in fibers.into_iter().rev() {
        fiber.dispose().await.unwrap();
    }
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

harness::cordis_test! {
async fn dispose_joins_caller_cancelled_suspension_before_crossing_terminal_barrier() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["blocking-around", "consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }

    let entered = Arc::new(Notify::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let listener = Lookup::on_around(&captures.0.lock()[0], ListenerOptions::default(), {
        let entered = entered.clone();
        let cancelled = cancelled.clone();
        let release = release.clone();
        move |_, _| {
            let entered = entered.clone();
            let guard = BlockingCancellationProbe {
                entered: cancelled.clone(),
                release: release.clone(),
            };
            async move {
                entered.notify_one();
                let _guard = guard;
                pending::<Result<String, NativePortableEventError>>().await
            }
        }
    })
    .unwrap();
    let suspended = captures.0.lock()[1]
        .suspend_portable_waterfall(
            lookup_contract(),
            cordis_core::event::Routing::Unscoped,
            Lookup::encode_args("dispose".into()).unwrap(),
        )
        .unwrap();
    let caller = tokio::spawn(suspended.suspend());
    entered.notified().await;
    caller.abort();
    let _ = caller.await;
    while !cancelled.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }

    {
        let mut disposing = std::pin::pin!(fibers[1].dispose());
        let first_poll = poll_fn(|cx| std::task::Poll::Ready(disposing.as_mut().poll(cx))).await;
        {
            let (released, wake) = &*release;
            *released.lock() = true;
            wake.notify_all();
        }
        assert!(
            first_poll.is_pending(),
            "dispose crossed the generation barrier before cancelled work joined"
        );
        disposing.await.unwrap();
    }
    assert!(cancelled.load(Ordering::SeqCst));
    assert!(listener.remove());

    fibers[0].dispose().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

harness::cordis_test! {
async fn native_around_preserves_codec_error_identity() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["around", "caller"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let around = contexts[0]
        .on_native_around::<Lookup, _, _>(ListenerOptions::default(), |_, _| async move {
            Err(NativePortableEventError::Codec(NativePortableCodecError {
                code: "lookup/around-codec".into(),
                message: "around codec refusal".into(),
            }))
        })
        .unwrap();

    let error = contexts[1]
        .waterfall_native::<Lookup, _, _>("start".to_string(), |value| async move { Ok(value) })
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("expected codec failure to retain its domain identity");
    };
    assert_eq!(failure.kind(), InvocationFailureKind::ReturnedError);
    assert!(failure.diagnostic().contains("lookup/around-codec"));
    assert!(failure.diagnostic().contains("around codec refusal"));
    assert!(around.remove());

    let _encoding = contexts[0]
        .on_native_around::<Lookup, _, _>(ListenerOptions::default(), |_, _| async move {
            Ok("invalid-output".to_string())
        })
        .unwrap();
    let error = contexts[1]
        .waterfall_native::<Lookup, _, _>("start".to_string(), |value| async move { Ok(value) })
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("expected output codec failure to retain its domain identity");
    };
    assert_eq!(failure.kind(), InvocationFailureKind::ReturnedError);
    assert!(failure.diagnostic().contains("lookup/invalid-output"));
    assert!(
        failure
            .diagnostic()
            .contains("output violates the generated schema")
    );

    for fiber in fibers.into_iter().rev() {
        fiber.dispose().await.unwrap();
    }
}
}

harness::cordis_test! {
async fn native_around_preserves_downstream_invocation_failure() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["outer", "downstream", "caller"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let _outer = contexts[0]
        .on_native_around::<Lookup, _, _>(ListenerOptions::default(), |value, next| async move {
            next.call(value).await
        })
        .unwrap();
    let _downstream = contexts[1]
        .on_native_around::<Lookup, _, _>(ListenerOptions::default(), |_, _| async move {
            panic!("downstream portable invocation panic")
        })
        .unwrap();

    let error = contexts[2]
        .waterfall_native::<Lookup, _, _>("start".into(), |value| async move { Ok(value) })
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("expected the downstream Invocation classification to survive Around");
    };
    assert_eq!(failure.kind(), InvocationFailureKind::Panic);
    assert!(
        failure
            .diagnostic()
            .contains("downstream portable invocation panic")
    );

    for fiber in fibers.into_iter().rev() {
        fiber.dispose().await.unwrap();
    }
}
}

harness::cordis_test! {
async fn native_query_preserves_domain_error_and_panic_classification() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["listener", "caller"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();

    let domain = contexts[0]
        .on_native_query::<Lookup, _, _>(ListenerOptions::default(), |_| async move {
            Err(PortableEventFailure {
                code: "lookup-denied".into(),
                message: "fixture refusal".into(),
            })
        })
        .unwrap();
    let error = contexts[1]
        .query_native::<Lookup>("domain".into())
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("expected one normalized domain invocation failure");
    };
    assert_eq!(failure.kind(), InvocationFailureKind::ReturnedError);
    assert!(failure.diagnostic().contains("lookup-denied"));
    assert!(failure.diagnostic().contains("fixture refusal"));
    assert!(domain.remove());

    let panicking = contexts[0]
        .on_native_query::<Lookup, _, _>(ListenerOptions::default(), |_| async move {
            panic!("portable listener panic")
        })
        .unwrap();
    let error = contexts[1]
        .query_native::<Lookup>("panic".into())
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("expected one normalized panic invocation failure");
    };
    assert_eq!(failure.kind(), InvocationFailureKind::Panic);
    assert!(failure.diagnostic().contains("portable listener panic"));
    assert!(panicking.remove());

    for fiber in fibers.into_iter().rev() {
        fiber.dispose().await.unwrap();
    }
}
}

harness::cordis_test! {
async fn generated_native_observer_and_mapper_are_generation_owned() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let plugin = ForeignPlugin::new("portable-event-plain", Arc::new(Executor(captures.clone())));
    let input = Plugin::prepare(&plugin, ()).unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let original = captures.0.lock()[0].clone();
    let observed = Arc::new(AtomicUsize::new(0));
    let observer = Lookup::on_observer(&original, ListenerOptions::default(), {
        let observed = observed.clone();
        move |value| {
            assert_eq!(value, "observed");
            observed.fetch_add(1, Ordering::SeqCst);
            async { Ok(()) }
        }
    })
    .unwrap();
    assert_eq!(
        Lookup::query(&root, "observed".into()).await.unwrap(),
        QueryOutcome::Miss
    );
    assert_eq!(observed.load(Ordering::SeqCst), 1);

    fiber.restart().await.unwrap();
    assert!(!observer.remove());
    assert!(matches!(
        Lookup::on_mapper(&original, ListenerOptions::default(), |value| async {
            Ok(value)
        }),
        Err(NativePortableEventError::StaleGeneration)
    ));
    let replacement = captures.0.lock()[1].clone();
    let mapper = Lookup::on_mapper(
        &replacement,
        ListenerOptions::default(),
        |value| async move { Ok(format!("{value}:mapped")) },
    )
    .unwrap();
    assert_eq!(
        Lookup::waterfall(&root, "value".into(), |value| async move { Ok(value) })
            .await
            .unwrap(),
        "value:mapped"
    );
    assert!(mapper.remove());
    assert_eq!(
        Lookup::waterfall(&root, "value".into(), |value| async move { Ok(value) })
            .await
            .unwrap(),
        "value"
    );
    fiber.dispose().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}
