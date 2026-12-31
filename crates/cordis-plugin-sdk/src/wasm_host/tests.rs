use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context as TaskContext, Poll};

use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::v1::{AbiStatusCode, CodecMask, WireCodec};

use super::{
    TypedHandleSlab, WasmCloseReason, WasmExecutor, WasmPluginRuntime, WasmPortableServiceEntry,
    WasmScopeResource, WasmServiceRealmResource, WasmStreamRxOps, WasmStreamRxResource,
};
use crate::error::{PluginError, PluginResult};

#[test]
fn typed_handle_slab_enforces_table_identity_and_releases_on_last_lease_drop() {
    struct DropCanary(Arc<AtomicBool>);
    impl Drop for DropCanary {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let realm_slab = TypedHandleSlab::<(u32, DropCanary)>::new();
    let scope_slab = TypedHandleSlab::<u32>::new();
    assert_ne!(realm_slab.table_id(), scope_slab.table_id());
    assert!(realm_slab.is_empty());

    let dropped = Arc::new(AtomicBool::new(false));
    let realm_res = WasmServiceRealmResource::from_lease(
        realm_slab.insert((77, DropCanary(Arc::clone(&dropped)))),
    );
    let scope_res = WasmScopeResource::from_lease(scope_slab.insert(99));
    assert_eq!(realm_slab.len(), 1);
    assert_eq!(realm_slab.with(realm_res.lease(), |(v, _)| *v).unwrap(), 77);
    assert_eq!(
        realm_slab
            .with_many(&[realm_res.lease()], |items| items[0].0)
            .unwrap(),
        77
    );

    // Cross-table lease lookup must fail closed with InvalidArg.
    let cross_err = realm_slab
        .with(scope_res.lease(), |(v, _)| *v)
        .expect_err("foreign slab lease must fail closed");
    assert_eq!(cross_err.status_code(), AbiStatusCode::InvalidArg);

    let cross_batch_err = realm_slab
        .with_many(&[realm_res.lease(), scope_res.lease()], |items| items.len())
        .expect_err("foreign slab lease in batch must fail closed");
    assert_eq!(cross_batch_err.status_code(), AbiStatusCode::InvalidArg);

    let cloned_realm = realm_res.clone();
    drop(realm_res);
    assert!(!dropped.load(Ordering::SeqCst));
    assert_eq!(realm_slab.len(), 1);

    drop(cloned_realm);
    assert!(dropped.load(Ordering::SeqCst));
    assert!(realm_slab.is_empty());
}

#[test]
fn wasm_executor_zero_box_waker_drains_ready_tasks_and_detects_deadlock() {
    let exec = WasmExecutor::new();
    let order = Arc::new(parking_lot::Mutex::new(Vec::new()));

    let o1 = Arc::clone(&order);
    exec.spawn(Box::pin(async move {
        o1.lock().push("bg-ready");
    }));

    let o2 = Arc::clone(&order);
    let result = exec
        .block_on(async move {
            o2.lock().push("root-done");
            42u32
        })
        .expect("block_on drains ready tasks before returning");
    assert_eq!(result, 42);
    assert_eq!(&*order.lock(), &["root-done", "bg-ready"]);

    struct NeverReady;
    impl Future for NeverReady {
        type Output = ();
        fn poll(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<()> {
            Poll::Pending
        }
    }

    let err = exec
        .block_on(NeverReady)
        .expect_err("pending root with empty ready queue must deadlock-fail");
    assert_eq!(err.code.as_deref(), Some("cordis/wasm-pending-deadlock"));
}

#[test]
fn wasm_plugin_runtime_skips_occupied_ids_rejects_saturation_and_aggregates_lifo_errors() {
    let rt = WasmPluginRuntime::with_max_callbacks(2);
    let id1 = rt
        .register_service(Arc::new(|_m, _c, b| Box::pin(async move { Ok(b) })))
        .expect("slot 1");
    let id2 = rt
        .register_service(Arc::new(|_m, _c, b| Box::pin(async move { Ok(b) })))
        .expect("slot 2");
    assert_ne!(id1, 0);
    assert_ne!(id2, 0);
    assert_ne!(id1, id2);

    let sat_err = rt
        .register_service(Arc::new(|_m, _c, b| Box::pin(async move { Ok(b) })))
        .expect_err("3rd callback must fail closed with QuotaExceeded");
    assert_eq!(sat_err.status_code(), AbiStatusCode::QuotaExceeded);

    // Portable observer roundtrip.
    let obs_seen = Arc::new(AtomicUsize::new(0));
    let seen_clone = Arc::clone(&obs_seen);
    let obs_id = rt
        .register_portable_observer(Arc::new(move |svc, entry| {
            let seen_clone = Arc::clone(&seen_clone);
            Box::pin(async move {
                assert_eq!(svc, "demo.svc");
                assert!(entry.is_some());
                seen_clone.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }))
        .expect("register portable observer");
    rt.on_portable_service_change(
        obs_id,
        "demo.svc".to_owned(),
        Some(WasmPortableServiceEntry {
            name: "demo.svc".to_owned(),
            codecs: CodecMask::from_codec(WireCodec::Json),
            contract_fingerprint: None,
        }),
    )
    .expect("deliver portable service change");
    assert_eq!(obs_seen.load(Ordering::SeqCst), 1);

    // LIFO multi-error cleanup aggregation preserves first status/code and appends tail diagnostics.
    let order = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let o_a = Arc::clone(&order);
    rt.register_try_cleanup(Box::new(move || {
        Box::pin(async move {
            o_a.lock().push("first-registered-runs-second");
            Err(PluginError::with_status(
                AbiStatusCode::Internal,
                "second failure",
            ))
        })
    }));
    let o_b = Arc::clone(&order);
    rt.register_try_cleanup(Box::new(move || {
        Box::pin(async move {
            o_b.lock().push("second-registered-runs-first");
            Err(PluginError::with_status(
                AbiStatusCode::Timeout,
                "first failure",
            ))
        })
    }));

    let err = rt
        .dispose(WasmCloseReason::Dispose)
        .expect_err("dispose must aggregate all LIFO cleanup errors");
    assert_eq!(
        &*order.lock(),
        &[
            "second-registered-runs-first",
            "first-registered-runs-second"
        ]
    );
    assert_eq!(err.status_code(), AbiStatusCode::Timeout);
    assert_eq!(err.code.as_deref(), Some("cordis/timeout"));
    assert!(
        err.message.contains("first failure")
            && err.message.contains("[cordis/internal] second failure"),
        "unexpected aggregated message: {}",
        err.message
    );
}

#[test]
fn stream_rx_export_disarms_local_drop_close_and_rejects_second_export() {
    struct ExportableRx(Arc<AtomicUsize>);
    impl WasmStreamRxOps for ExportableRx {
        fn recv(&self) -> PluginResult<Option<(WireCodec, AbiBytes)>> {
            Ok(None)
        }
        fn grant(&self, _credit: u32) -> PluginResult<()> {
            Ok(())
        }
        fn close(&self) -> PluginResult<()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn export(&self) -> PluginResult<(u64, u64)> {
            Ok((11, 22))
        }
    }

    let closes = Arc::new(AtomicUsize::new(0));
    let rx = WasmStreamRxResource::new(ExportableRx(Arc::clone(&closes)));
    assert_eq!(rx.export().expect("first export"), (11, 22));
    assert_eq!(
        rx.export()
            .expect_err("second export rejected")
            .status_code(),
        AbiStatusCode::InvalidArg
    );
    drop(rx);
    assert_eq!(
        closes.load(Ordering::SeqCst),
        0,
        "exported stream-rx must disarm local drop-close"
    );
}
