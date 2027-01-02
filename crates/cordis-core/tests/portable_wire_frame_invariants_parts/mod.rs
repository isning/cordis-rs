use super::*;

super::harness::cordis_test! {
/// Both synchronous panics in `invoke_frame` and async panics in `fut.poll` are
/// contained into `PortableServiceError::ProviderPanicked` without unwinding.
async fn provider_panics_in_invoke_frame_and_poll_are_contained() {
    struct SyncPanicEndpoint;
    impl PortableServiceEndpoint for SyncPanicEndpoint {
        fn invoke(&self, _request: ValuePacket) -> PortableServiceFuture {
            unreachable!()
        }

        fn invoke_frame(&self, _frame: PortableWireFrame) -> PortableFrameFuture {
            panic!("sync invoke_frame boom")
        }
    }

    struct AsyncPanicEndpoint;
    impl PortableServiceEndpoint for AsyncPanicEndpoint {
        fn invoke(&self, _request: ValuePacket) -> PortableServiceFuture {
            unreachable!()
        }

        fn invoke_frame(&self, _frame: PortableWireFrame) -> PortableFrameFuture {
            Box::pin(async move {
                panic!("async poll boom");
            })
        }
    }

    let root = Context::new();
    let c_sync = test_contract("panic_sync");
    let c_async = test_contract("panic_async");

    let p_sync = spawn_provider(
        &root,
        "c3.panic-sync",
        &c_sync,
        PortableExecutionDomain::reentrant(),
        Arc::new(SyncPanicEndpoint),
    )
    .await;
    let p_async = spawn_provider(
        &root,
        "c3.panic-async",
        &c_async,
        PortableExecutionDomain::reentrant(),
        Arc::new(AsyncPanicEndpoint),
    )
    .await;

    let svc_sync = resolve_ref(
        &root,
        "c3.panic-sync",
        &c_sync,
        PortableExecutionDomain::reentrant(),
    );
    let svc_async = resolve_ref(
        &root,
        "c3.panic-async",
        &c_async,
        PortableExecutionDomain::reentrant(),
    );

    match svc_sync.invoke_frame(empty_frame("boom", 1, &[])).await {
        Err(PortableServiceError::ProviderPanicked { diagnostic }) => {
            assert_eq!(diagnostic, "sync invoke_frame boom");
        }
        other => panic!("expected ProviderPanicked, got {other:?}"),
    }

    match svc_async.invoke_frame(empty_frame("boom", 1, &[])).await {
        Err(PortableServiceError::ProviderPanicked { diagnostic }) => {
            assert_eq!(diagnostic, "async poll boom");
        }
        other => panic!("expected ProviderPanicked, got {other:?}"),
    }

    // Both providers must dispose cleanly with no leaked disposables.
    tokio::time::timeout(TIMEOUT, p_sync.dispose())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(TIMEOUT, p_async.dispose())
        .await
        .unwrap()
        .unwrap();
}

/// Caller early `Drop` MUST NOT drop an admitted provider future inline;
/// instead it detaches onto Cordis's completion runtime so the provider future
/// finishes naturally when its gate opens.
async fn caller_early_drop_detaches_admitted_future_without_inline_drop() {
    struct GatedEndpoint {
        gate: Arc<tokio::sync::Notify>,
        completed: Arc<tokio::sync::Notify>,
        completed_count: Arc<AtomicUsize>,
        dropped_early: Arc<AtomicBool>,
    }

    impl PortableServiceEndpoint for GatedEndpoint {
        fn invoke(&self, _request: ValuePacket) -> PortableServiceFuture {
            unreachable!()
        }

        fn invoke_frame(&self, frame: PortableWireFrame) -> PortableFrameFuture {
            let gate = self.gate.clone();
            let completed = self.completed.clone();
            let completed_count = self.completed_count.clone();
            let dropped_early = self.dropped_early.clone();
            Box::pin(async move {
                struct EarlyDropDetector {
                    finished: bool,
                    flag: Arc<AtomicBool>,
                }
                impl Drop for EarlyDropDetector {
                    fn drop(&mut self) {
                        if !self.finished {
                            self.flag.store(true, Ordering::SeqCst);
                        }
                    }
                }
                let mut detector = EarlyDropDetector {
                    finished: false,
                    flag: dropped_early,
                };
                gate.notified().await;
                detector.finished = true;
                completed_count.fetch_add(1, Ordering::SeqCst);
                completed.notify_one();
                Ok(frame)
            })
        }
    }

    let root = Context::new();
    let contract = test_contract("early_drop");
    let gate = Arc::new(tokio::sync::Notify::new());
    let completed = Arc::new(tokio::sync::Notify::new());
    let completed_count = Arc::new(AtomicUsize::new(0));
    let dropped_early = Arc::new(AtomicBool::new(false));

    let provider = spawn_provider(
        &root,
        "c3.early-drop",
        &contract,
        PortableExecutionDomain::reentrant(),
        Arc::new(GatedEndpoint {
            gate: gate.clone(),
            completed: completed.clone(),
            completed_count: completed_count.clone(),
            dropped_early: dropped_early.clone(),
        }),
    )
    .await;

    let svc = resolve_ref(
        &root,
        "c3.early-drop",
        &contract,
        PortableExecutionDomain::reentrant(),
    );

    let mut fut = Box::pin(svc.invoke_frame(empty_frame("detach", 1, b"ok")));
    assert!(futures::poll!(fut.as_mut()).is_pending());

    // Drop the caller future early; provider future must NOT be dropped inline.
    drop(fut);
    assert!(
        !dropped_early.load(Ordering::SeqCst),
        "caller Drop must not drop an admitted provider future inline"
    );

    // Open the gate; the detached completion task must finish the provider future.
    gate.notify_one();
    tokio::time::timeout(TIMEOUT, completed.notified())
        .await
        .expect("detached provider future must run to completion");
    assert_eq!(completed_count.load(Ordering::SeqCst), 1);
    assert!(!dropped_early.load(Ordering::SeqCst));

    // Provider dispose must complete cleanly.
    tokio::time::timeout(TIMEOUT, provider.dispose())
        .await
        .unwrap()
        .unwrap();
}

async fn mixed_emit_prevalidates_eligible_wire_codecs_and_contains_encoder_panics() {
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use cordis_core::event::{
        DispatchError, Event, ListenerOptions, OpaqueWirePayload, Routing, observer,
    };
    use cordis_core::event::{WireCodecId, WireCodecMask};

    struct MixedEvt;
    impl Event for MixedEvt {
        const NAME: &'static str = "wire.mixed";
        type Args = u32;
        type Output = ();
    }

    let root = Context::new();
    let native_hits = Arc::new(AtomicUsize::new(0));
    let native_hits_cb = Arc::clone(&native_hits);
    let _native_reg = root
        .on_with::<MixedEvt, _>(
            observer(move |_ctx, _arg: u32| {
                let native_hits_cb = Arc::clone(&native_hits_cb);
                async move {
                    native_hits_cb.fetch_add(1, Ordering::SeqCst);
                    Ok::<(), Infallible>(())
                }
            }),
            ListenerOptions::default(),
        )
        .expect("register native listener");

    // Register a WireOnly listener accepting only codec bit 0b0001.
    let _wire_reg = root
        .on_wire_with(
            MixedEvt::NAME,
            WireCodecMask::from_bits(0b0001),
            observer(|_ctx, _payload: OpaqueWirePayload| async move { Ok::<(), Infallible>(()) }),
            ListenerOptions::default(),
        )
        .expect("register wire listener");

    // Emit with mismatched codec bit 0b0010 -> must fail BEFORE native listener runs.
    let bad_codec = WireCodecId::from_bit(0b0010).unwrap();
    let err = root
        .emit_with_wire_codec::<MixedEvt, _, Infallible>(Routing::Unscoped, 42, move |v: &u32| {
            Ok(OpaqueWirePayload {
                codec: bad_codec,
                bytes: WireBytes::Shared(Arc::from(v.to_le_bytes().as_slice())),
                origin_tag: None,
            })
        })
        .await
        .expect_err("mismatched wire codec must fail preflight");
    assert!(matches!(err, DispatchError::WireCodecUnsupported { .. }));
    assert_eq!(
        native_hits.load(Ordering::SeqCst),
        0,
        "native hook must not run before WireOnly codec preflight"
    );

    // Panicking encoder must be contained rather than unwinding caller.
    let err = root
        .emit_with_wire_codec::<MixedEvt, _, Infallible>(
            Routing::Unscoped,
            42,
            |_v: &u32| -> Result<OpaqueWirePayload, Infallible> {
                panic!("encoder boom");
            },
        )
        .await
        .expect_err("panicking encoder must be contained");
    assert!(
        matches!(err, DispatchError::Invocation(_)),
        "expected WireCodecError, got {err:?}"
    );
}
}
