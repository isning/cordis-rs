use super::*;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context as TaskContext, Poll};

fn block_on_ready<F: Future>(fut: F) -> F::Output {
    let mut fut = core::pin::pin!(fut);
    let mut cx = TaskContext::from_waker(std::task::Waker::noop());
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("future unexpectedly returned Poll::Pending in block_on_ready"),
    }
}

#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
struct NeverReady;
#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
impl Future for NeverReady {
    type Output = ();
    fn poll(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        Poll::Pending
    }
}

#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
#[test]
fn wasm_executor_detects_pending_deadlock() {
    let exec = WasmExecutor::new();
    let err = exec.block_on(NeverReady).unwrap_err();
    assert_eq!(err.code.as_deref(), Some("cordis/wasm-pending-deadlock"));
}

#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
#[test]
fn wasm_executor_drives_ready_and_spawned_tasks() {
    let exec = WasmExecutor::new();
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag2 = std::sync::Arc::clone(&flag);
    exec.spawn(Box::pin(async move {
        flag2.store(true, std::sync::atomic::Ordering::SeqCst);
    }));

    struct YieldOnce(bool);
    impl Future for YieldOnce {
        type Output = u32;
        fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
            if !self.0 {
                self.0 = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            } else {
                Poll::Ready(42)
            }
        }
    }

    let res = exec.block_on(YieldOnce(false)).expect("should complete");
    assert_eq!(res, 42);
    assert!(flag.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn select_event_codec_fails_closed_on_empty_intersection() {
    let local = CodecMask::from_codec(WireCodec::Rkyv);
    let remote = CodecMask::from_codec(WireCodec::Json);
    assert_eq!(select_event_codec(local, remote), None);

    let shared =
        CodecMask::from_codec(WireCodec::Cbor).union(CodecMask::from_codec(WireCodec::Json));
    assert_eq!(
        select_event_codec(shared, CodecMask::ALL),
        Some(WireCodec::Cbor)
    );
}

#[test]
fn bounded_cbor_and_postcard_reject_oversized_payloads() {
    let oversized = AbiBytes::from_vec(vec![0u8; BoundaryLimits::DEFAULT.max_payload_bytes + 1]);
    let err = decode_portable::<Vec<u8>>(WireCodec::Cbor, &oversized).unwrap_err();
    assert_eq!(err.status_code(), AbiStatusCode::QuotaExceeded);

    let err2 = decode_portable::<Vec<u8>>(WireCodec::Postcard, &oversized).unwrap_err();
    assert_eq!(err2.status_code(), AbiStatusCode::QuotaExceeded);
}

#[test]
fn disarm_effect_on_drop_disarms_flag() {
    let (guard, armed) = DisarmEffectOnDrop::new();
    assert!(armed.load(std::sync::atomic::Ordering::Acquire));
    drop(guard);
    assert!(!armed.load(std::sync::atomic::Ordering::Acquire));
}

#[test]
fn abi_slice_roundtrip() {
    let data = [10u32, 20, 30];
    let slice = AbiSlice::from_slice(&data);
    assert_eq!(slice.len(), 3);
    assert!(!slice.is_empty());
    assert_eq!(slice.as_slice().unwrap(), &[10, 20, 30]);
}

#[test]
fn service_return_error_mapping() {
    let ok_res: PluginResult<u32> = ServiceReturn::from_ok(7);
    assert_eq!(ok_res.unwrap(), 7);

    let err_res: PluginResult<u32> = ServiceReturn::from_err(PluginError::new("boom"));
    assert!(err_res.is_err());

    let svc_err: Result<u32, ServiceError> = ServiceReturn::from_err(PluginError::new("svc fail"));
    assert!(svc_err.unwrap_err().to_string().contains("svc fail"));
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wasm-guest-sim"))]
#[test]
fn wasm_executor_cross_thread_waker_wake() {
    let exec = WasmExecutor::new();
    let spawned_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let spawned_done_clone = std::sync::Arc::clone(&spawned_done);

    struct CrossThreadWake(bool);
    impl Future for CrossThreadWake {
        type Output = u32;
        fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
            if !self.0 {
                self.0 = true;
                let waker = cx.waker().clone();
                std::thread::spawn(move || waker.wake())
                    .join()
                    .expect("waker thread panicked");
                Poll::Pending
            } else {
                Poll::Ready(99)
            }
        }
    }

    exec.spawn(Box::pin(async move {
        let v = CrossThreadWake(false).await;
        assert_eq!(v, 99);
        spawned_done_clone.store(true, std::sync::atomic::Ordering::SeqCst);
    }));

    struct WaitSpawned {
        done: std::sync::Arc<std::sync::atomic::AtomicBool>,
        root_step: CrossThreadWake,
    }
    impl Future for WaitSpawned {
        type Output = u32;
        fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
            if !self.done.load(std::sync::atomic::Ordering::SeqCst) {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Pin::new(&mut self.root_step).poll(cx)
        }
    }

    let out = exec
        .block_on(WaitSpawned {
            done: std::sync::Arc::clone(&spawned_done),
            root_step: CrossThreadWake(false),
        })
        .expect("should complete");
    assert_eq!(out, 99);
    assert!(spawned_done.load(std::sync::atomic::Ordering::SeqCst));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn stabby_apply_trampoline_catches_prepare_panic() {
    struct PanickingPreparePlugin;
    impl CordisPluginEntry for PanickingPreparePlugin {
        const NAME: &'static str = "test.panicking.prepare";
        const VERSION: &'static str = "0.1.0";
        type Config = ();

        fn prepare(_config: Self::Config) -> Result<Self::Config, ConfigError> {
            panic!("boom inside prepare");
        }

        fn apply(_ctx: Context, _prepared: Self::Config) -> BoxFuture<'static, PluginResult<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    let entry = match crate::entry::make_stabby_entry::<PanickingPreparePlugin>(
        cordis_plugin_abi::stabby_v1::ABI_VERSION,
    ) {
        cordis_plugin_abi::v1::AbiOutcome::Ok(e) => e,
        _ => panic!("expected Ok entry"),
    };
    let fut = (entry.apply)(
        cordis_plugin_abi::stabby_v1::AbiHostContext::NULL,
        AbiBytes::from_slice(b"null"),
    );
    let outcome = block_on_ready(fut);
    match outcome {
        cordis_plugin_abi::v1::AbiOutcome::Panicked(msg) => {
            assert!(msg.as_str().contains("boom inside prepare"));
        }
        other => panic!("expected AbiOutcome::Panicked, got {other:?}"),
    }
}

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
#[test]
fn cordis_stream_rx_drop_wakes_blocked_sender() {
    use core::task::{RawWaker, RawWakerVTable, Waker};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    unsafe fn clone_waker(data: *const ()) -> RawWaker {
        let arc = unsafe { Arc::from_raw(data.cast::<AtomicUsize>()) };
        let cloned = Arc::clone(&arc);
        core::mem::forget(arc);
        RawWaker::new(Arc::into_raw(cloned).cast::<()>(), &WAKER_VT)
    }
    unsafe fn wake_waker(data: *const ()) {
        let arc = unsafe { Arc::from_raw(data.cast::<AtomicUsize>()) };
        arc.fetch_add(1, Ordering::SeqCst);
    }
    unsafe fn wake_by_ref_waker(data: *const ()) {
        let arc = unsafe { Arc::from_raw(data.cast::<AtomicUsize>()) };
        arc.fetch_add(1, Ordering::SeqCst);
        core::mem::forget(arc);
    }
    unsafe fn drop_waker(data: *const ()) {
        let _ = unsafe { Arc::from_raw(data.cast::<AtomicUsize>()) };
    }
    static WAKER_VT: RawWakerVTable =
        RawWakerVTable::new(clone_waker, wake_waker, wake_by_ref_waker, drop_waker);

    let wakes = Arc::new(AtomicUsize::new(0));
    let waker = unsafe {
        Waker::from_raw(RawWaker::new(
            Arc::into_raw(Arc::clone(&wakes)).cast(),
            &WAKER_VT,
        ))
    };
    let mut cx = TaskContext::from_waker(&waker);

    let queue = NativeBoundedQueue::<u32>::new(core::num::NonZeroU32::new(1).unwrap());
    let tx = CordisStreamTx::from_native(Arc::clone(&queue), None);
    let rx = CordisStreamRx::from_native(queue);

    let mut first_send = Box::pin(tx.send(1));
    assert!(
        matches!(first_send.as_mut().poll(&mut cx), Poll::Ready(Ok(()))),
        "first send fits in credit"
    );
    drop(first_send);

    let mut second_send = Box::pin(tx.send(2));
    assert!(
        matches!(second_send.as_mut().poll(&mut cx), Poll::Pending),
        "second send must park once initial credit is exhausted"
    );
    assert_eq!(wakes.load(Ordering::SeqCst), 0);

    drop(rx);
    assert!(
        wakes.load(Ordering::SeqCst) >= 1,
        "dropping CordisStreamRx must wake the parked sender"
    );
    assert!(
        matches!(second_send.as_mut().poll(&mut cx), Poll::Ready(Err(_))),
        "parked send must resolve with Err once CordisStreamRx is dropped"
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn stabby_spawn_task_abort_cancels_task_cleanly() {
    use cordis_plugin_abi::bytes::AbiStr;
    use cordis_plugin_abi::future::AbiFuture;
    use cordis_plugin_abi::stabby_v1::AbiHostContext;
    use cordis_plugin_abi::stabby_v1::{
        AbiEnvelope, AbiHostVtable, AbiNativeServiceLease, AbiOwnedPtr, AbiPortableServiceEntry,
        AbiProvideServiceRequest, AbiRealmMapping, AbiStreamPair, AbiTypeReport, EventCallbackFn,
        PortableServiceObserverFn, WirePrefixCallbackFn, stabby::option::Option as StabbyOption,
        stabby::vec::Vec as StabbyVec,
    };
    use cordis_plugin_abi::v1::{
        AbiContainerDirKind, AbiError, AbiHandleKind, AbiOutcome, ContractFingerprint, LogLevel,
    };
    use core::ffi::c_void;

    extern "C" fn stub_generation(_: *mut c_void) -> u64 {
        1
    }
    extern "C" fn stub_spawn_task(host_data: *mut c_void, future: AbiFuture<()>) -> AbiOutcome<()> {
        // SAFETY: `host_data` points to `captured: Option<AbiFuture<()>>` for the test's lifetime.
        unsafe {
            *host_data.cast::<Option<AbiFuture<()>>>() = Some(future);
        }
        AbiOutcome::Ok(())
    }
    extern "C" fn stub_clone_host(host_data: *mut c_void) -> *mut c_void {
        host_data
    }
    extern "C" fn stub_drop_host(_host_data: *mut c_void) {}
    extern "C" fn stub_register_effect(
        _: *mut c_void,
        _: extern "C" fn(*mut c_void),
        _: AbiOwnedPtr,
    ) -> AbiOutcome<()> {
        AbiOutcome::Ok(())
    }
    extern "C" fn stub_register_async_effect(
        _: *mut c_void,
        _: extern "C" fn(*mut c_void) -> AbiFuture<()>,
        _: AbiOwnedPtr,
    ) -> AbiOutcome<()> {
        AbiOutcome::Ok(())
    }
    extern "C" fn stub_provide_service(
        _: *mut c_void,
        _: AbiProvideServiceRequest,
    ) -> AbiOutcome<u64> {
        AbiOutcome::Ok(1)
    }
    extern "C" fn stub_unpublish_service(_: *mut c_void, _: u64) -> AbiOutcome<()> {
        AbiOutcome::Ok(())
    }
    extern "C" fn stub_lookup_native(
        _: *mut c_void,
        _: AbiStr,
        _: AbiTypeReport,
    ) -> AbiOutcome<AbiNativeServiceLease> {
        AbiOutcome::Err(AbiError::new(
            AbiStatusCode::NotFound,
            "not-found",
            "unused",
        ))
    }
    extern "C" fn stub_portable_codec_mask(_: *mut c_void, _: AbiStr) -> AbiOutcome<CodecMask> {
        AbiOutcome::Ok(CodecMask::EMPTY)
    }
    extern "C" fn stub_call_portable(
        _: *mut c_void,
        _: AbiStr,
        _: StabbyOption<ContractFingerprint>,
        _: WireCodec,
        _: AbiStr,
        _: AbiBytes,
    ) -> AbiFuture<AbiEnvelope> {
        AbiFuture::err(AbiError::new(
            AbiStatusCode::Unavailable,
            "unused",
            "unused",
        ))
    }
    extern "C" fn stub_list_portable(
        _: *mut c_void,
    ) -> AbiOutcome<StabbyVec<AbiPortableServiceEntry>> {
        AbiOutcome::Ok(StabbyVec::new())
    }
    extern "C" fn stub_observe_portable(
        _: *mut c_void,
        _: AbiOwnedPtr,
        _: PortableServiceObserverFn,
    ) -> AbiOutcome<u64> {
        AbiOutcome::Ok(1)
    }
    extern "C" fn stub_unregister_portable_observer(_: *mut c_void, _: u64) -> AbiOutcome<()> {
        AbiOutcome::Ok(())
    }
    extern "C" fn stub_register_event(
        _: *mut c_void,
        _: AbiStr,
        _: u8,
        _: u8,
        _: CodecMask,
        _: AbiOwnedPtr,
        _: EventCallbackFn,
    ) -> AbiOutcome<u64> {
        AbiOutcome::Ok(1)
    }
    extern "C" fn stub_unregister_event(_: *mut c_void, _: u64) -> AbiOutcome<()> {
        AbiOutcome::Ok(())
    }
    extern "C" fn stub_event_codec_mask(
        _: *mut c_void,
        _: AbiStr,
        _: StabbyOption<u64>,
    ) -> CodecMask {
        CodecMask::EMPTY
    }
    extern "C" fn stub_on_wire_prefix(
        _: *mut c_void,
        _: AbiStr,
        _: u8,
        _: CodecMask,
        _: AbiOwnedPtr,
        _: WirePrefixCallbackFn,
    ) -> AbiOutcome<u64> {
        AbiOutcome::Ok(1)
    }
    extern "C" fn stub_emit(
        _: *mut c_void,
        _: AbiStr,
        _: StabbyOption<u64>,
        _: WireCodec,
        _: AbiBytes,
        _: StabbyOption<u64>,
    ) -> AbiFuture<()> {
        AbiFuture::ok(())
    }
    extern "C" fn stub_query(
        _: *mut c_void,
        _: AbiStr,
        _: StabbyOption<u64>,
        _: WireCodec,
        _: AbiBytes,
        _: StabbyOption<u64>,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        AbiFuture::ok(StabbyOption::None())
    }
    extern "C" fn stub_waterfall(
        _: *mut c_void,
        _: AbiStr,
        _: StabbyOption<u64>,
        _: WireCodec,
        _: AbiBytes,
        _: StabbyOption<u64>,
    ) -> AbiFuture<AbiEnvelope> {
        AbiFuture::err(AbiError::new(
            AbiStatusCode::Unavailable,
            "unused",
            "unused",
        ))
    }
    extern "C" fn stub_u64(_: *mut c_void) -> AbiOutcome<u64> {
        AbiOutcome::Ok(1)
    }
    extern "C" fn stub_with_iso(_: *mut c_void, _: AbiStr) -> AbiOutcome<*mut c_void> {
        AbiOutcome::Ok(core::ptr::null_mut())
    }
    extern "C" fn stub_with_realms(
        _: *mut c_void,
        _: StabbyVec<AbiRealmMapping>,
    ) -> AbiOutcome<*mut c_void> {
        AbiOutcome::Ok(core::ptr::null_mut())
    }
    extern "C" fn stub_with_scope(_: *mut c_void) -> AbiOutcome<*mut c_void> {
        AbiOutcome::Ok(core::ptr::null_mut())
    }
    extern "C" fn stub_drop_handle(_: *mut c_void, _: AbiHandleKind, _: u64) {}
    extern "C" fn stub_log(_: *mut c_void, _: LogLevel, _: AbiStr, _: AbiStr) {}
    extern "C" fn stub_caller_id(_: *mut c_void) -> AbiOutcome<StabbyOption<AbiStr>> {
        AbiOutcome::Ok(StabbyOption::None())
    }
    extern "C" fn stub_caller_perm(_: *mut c_void, _: AbiStr) -> bool {
        false
    }
    extern "C" fn stub_container_dir(_: *mut c_void, _: AbiContainerDirKind) -> AbiOutcome<AbiStr> {
        AbiOutcome::Err(AbiError::new(
            AbiStatusCode::Unavailable,
            "unused",
            "unused",
        ))
    }
    extern "C" fn stub_stream_open(_: *mut c_void, _: u32) -> AbiOutcome<AbiStreamPair> {
        AbiOutcome::Err(AbiError::new(
            AbiStatusCode::Unavailable,
            "unused",
            "unused",
        ))
    }
    extern "C" fn stub_stream_send(
        _: *mut c_void,
        _: u64,
        _: WireCodec,
        _: AbiBytes,
    ) -> AbiFuture<()> {
        AbiFuture::ok(())
    }
    extern "C" fn stub_stream_recv(_: *mut c_void, _: u64) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        AbiFuture::ok(StabbyOption::None())
    }
    extern "C" fn stub_stream_grant(_: *mut c_void, _: u64, _: u32) -> AbiOutcome<()> {
        AbiOutcome::Ok(())
    }
    extern "C" fn stub_stream_close(_: *mut c_void, _: u64) -> AbiOutcome<()> {
        AbiOutcome::Ok(())
    }
    extern "C" fn stub_stream_prepare_export_rx(_: *mut c_void, _: u64) -> AbiOutcome<u64> {
        AbiOutcome::Ok(1)
    }
    extern "C" fn stub_stream_transfer_u64(_: *mut c_void, _: u64, _: u64) -> AbiOutcome<()> {
        AbiOutcome::Ok(())
    }

    static VTABLE: AbiHostVtable = AbiHostVtable {
        generation: stub_generation,
        register_effect: stub_register_effect,
        register_async_effect: stub_register_async_effect,
        spawn_task: stub_spawn_task,
        provide_service: stub_provide_service,
        unpublish_service: stub_unpublish_service,
        lookup_native_service: stub_lookup_native,
        portable_service_codec_mask: stub_portable_codec_mask,
        call_portable_service: stub_call_portable,
        list_portable_services: stub_list_portable,
        observe_portable_services: stub_observe_portable,
        unregister_portable_observer: stub_unregister_portable_observer,
        register_event_listener: stub_register_event,
        unregister_event: stub_unregister_event,
        event_codec_mask: stub_event_codec_mask,
        on_wire_prefix: stub_on_wire_prefix,
        emit_event: stub_emit,
        query_event: stub_query,
        waterfall_event: stub_waterfall,
        new_service_realm: stub_u64,
        with_isolated_service: stub_with_iso,
        with_service_realms: stub_with_realms,
        scope: stub_u64,
        with_child_scope: stub_with_scope,
        drop_handle: stub_drop_handle,
        log: stub_log,
        clone_host: stub_clone_host,
        drop_host: stub_drop_host,
        caller_plugin_id: stub_caller_id,
        caller_has_permission: stub_caller_perm,
        container_dir: stub_container_dir,
        stream_open: stub_stream_open,
        stream_send: stub_stream_send,
        stream_recv: stub_stream_recv,
        stream_grant: stub_stream_grant,
        stream_close: stub_stream_close,
        stream_prepare_export_rx: stub_stream_prepare_export_rx,
        stream_claim_rx: stub_stream_transfer_u64,
        stream_close_if_unclaimed: stub_stream_transfer_u64,
    };

    struct DropObserverFuture {
        dropped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }
    impl Future for DropObserverFuture {
        type Output = u32;
        fn poll(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
            Poll::Pending
        }
    }
    impl Drop for DropObserverFuture {
        fn drop(&mut self) {
            self.dropped
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    let waker = core::task::Waker::noop();
    let mut cx = TaskContext::from_waker(waker);
    let mut captured: Option<AbiFuture<()>> = None;
    let host =
        unsafe { AbiHostContext::from_raw_parts((&raw mut captured).cast::<c_void>(), &VTABLE) };
    let ctx = Context::from_stabby(host);
    let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let handle = ctx
        .spawn_task(DropObserverFuture {
            dropped: std::sync::Arc::clone(&dropped),
        })
        .expect("spawn_task should succeed");

    let mut spawned = captured
        .take()
        .expect("stub_spawn_task must receive AbiFuture");
    assert!(
        matches!(Pin::new(&mut spawned).poll(&mut cx), Poll::Pending),
        "task should park before abort"
    );
    assert!(!dropped.load(std::sync::atomic::Ordering::SeqCst));

    handle.abort();
    match Pin::new(&mut spawned).poll(&mut cx) {
        Poll::Ready(AbiOutcome::Ok(())) => {}
        other => panic!("aborted spawned AbiFuture should resolve Ok(()), got {other:?}"),
    }
    drop(spawned);
    assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));

    let mut join_fut = Box::pin(handle.join());
    assert_eq!(join_fut.as_mut().poll(&mut cx), Poll::Ready(None));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn stabby_stream_service_and_null_host_error_arms_table() {
    use cordis_plugin_abi::bytes::AbiStr;
    use cordis_plugin_abi::future::AbiFuture;
    use cordis_plugin_abi::stabby_v1::{
        AbiEnvelope, AbiHostContext, AbiHostVtable, AbiNativeServiceLease, AbiOwnedPtr,
        AbiPortableServiceEntry, AbiProvideServiceRequest, AbiRealmMapping, AbiStreamPair,
        AbiTypeReport, EventCallbackFn, PortableServiceObserverFn, WirePrefixCallbackFn,
        stabby::option::Option as StabbyOption, stabby::vec::Vec as StabbyVec,
    };
    use cordis_plugin_abi::v1::{
        AbiContainerDirKind, AbiError, AbiHandleKind, AbiOutcome, ContractFingerprint, LogLevel,
    };
    use core::ffi::c_void;
    use core::num::NonZeroU32;

    #[derive(Clone, Copy)]
    enum StubMode {
        OkEmpty,
        OkJsonOnly,
        ErrNotFound,
        ErrOther,
        Panicked,
    }

    fn make_err(status: AbiStatusCode, msg: &str) -> AbiError {
        AbiError::new(status, status.default_code(), msg)
    }

    extern "C" fn mode_gen(data: *mut c_void) -> u64 {
        if data.is_null() {
            0
        } else {
            data as usize as u64
        }
    }
    extern "C" fn noop_eff(
        _: *mut c_void,
        _: extern "C" fn(*mut c_void),
        _: AbiOwnedPtr,
    ) -> AbiOutcome<()> {
        AbiOutcome::Ok(())
    }
    extern "C" fn noop_aeff(
        _: *mut c_void,
        _: extern "C" fn(*mut c_void) -> AbiFuture<()>,
        _: AbiOwnedPtr,
    ) -> AbiOutcome<()> {
        AbiOutcome::Ok(())
    }
    extern "C" fn noop_spawn(_: *mut c_void, _: AbiFuture<()>) -> AbiOutcome<()> {
        AbiOutcome::Ok(())
    }
    extern "C" fn mode_provide(_: *mut c_void, _: AbiProvideServiceRequest) -> AbiOutcome<u64> {
        AbiOutcome::Ok(9)
    }
    extern "C" fn mode_u64_op(data: *mut c_void, _: u64) -> AbiOutcome<()> {
        match unsafe { *(data as *const StubMode) } {
            StubMode::OkEmpty | StubMode::OkJsonOnly => AbiOutcome::Ok(()),
            StubMode::ErrNotFound => AbiOutcome::Err(make_err(AbiStatusCode::NotFound, "missing")),
            StubMode::ErrOther => AbiOutcome::Err(make_err(AbiStatusCode::InvalidArg, "bad")),
            StubMode::Panicked => AbiOutcome::Panicked(AbiStr::from("boom")),
        }
    }
    extern "C" fn mode_lookup(
        _: *mut c_void,
        _: AbiStr,
        _: AbiTypeReport,
    ) -> AbiOutcome<AbiNativeServiceLease> {
        AbiOutcome::Err(make_err(AbiStatusCode::NotFound, "none"))
    }
    extern "C" fn mode_codec_mask(data: *mut c_void, _: AbiStr) -> AbiOutcome<CodecMask> {
        match unsafe { *(data as *const StubMode) } {
            StubMode::OkEmpty => AbiOutcome::Ok(CodecMask::EMPTY),
            StubMode::OkJsonOnly => AbiOutcome::Ok(CodecMask::from_codec(WireCodec::Json)),
            StubMode::ErrNotFound => {
                AbiOutcome::Err(make_err(AbiStatusCode::NotFound, "svc missing"))
            }
            StubMode::ErrOther => {
                AbiOutcome::Err(make_err(AbiStatusCode::InvalidArg, "svc invalid"))
            }
            StubMode::Panicked => AbiOutcome::Panicked(AbiStr::from("mask panic")),
        }
    }
    extern "C" fn mode_call_portable(
        data: *mut c_void,
        _: AbiStr,
        _: StabbyOption<ContractFingerprint>,
        codec: WireCodec,
        _: AbiStr,
        payload: AbiBytes,
    ) -> AbiFuture<AbiEnvelope> {
        match unsafe { *(data as *const StubMode) } {
            StubMode::OkEmpty | StubMode::OkJsonOnly => {
                AbiFuture::ok(AbiEnvelope::new(codec, payload))
            }
            StubMode::ErrNotFound => AbiFuture::err(make_err(AbiStatusCode::NotFound, "none")),
            StubMode::ErrOther => AbiFuture::err(make_err(AbiStatusCode::InvalidArg, "bad call")),
            StubMode::Panicked => {
                AbiFuture::new(async { AbiOutcome::Panicked(AbiStr::from("call panic")) })
            }
        }
    }
    extern "C" fn mode_list(_: *mut c_void) -> AbiOutcome<StabbyVec<AbiPortableServiceEntry>> {
        AbiOutcome::Ok(StabbyVec::new())
    }
    extern "C" fn mode_obs(
        _: *mut c_void,
        _: AbiOwnedPtr,
        _: PortableServiceObserverFn,
    ) -> AbiOutcome<u64> {
        AbiOutcome::Ok(1)
    }
    extern "C" fn mode_reg_ev(
        _: *mut c_void,
        _: AbiStr,
        _: u8,
        _: u8,
        _: CodecMask,
        _: AbiOwnedPtr,
        _: EventCallbackFn,
    ) -> AbiOutcome<u64> {
        AbiOutcome::Ok(1)
    }
    extern "C" fn mode_ev_mask(_: *mut c_void, _: AbiStr, _: StabbyOption<u64>) -> CodecMask {
        CodecMask::EMPTY
    }
    extern "C" fn mode_prefix(
        _: *mut c_void,
        _: AbiStr,
        _: u8,
        _: CodecMask,
        _: AbiOwnedPtr,
        _: WirePrefixCallbackFn,
    ) -> AbiOutcome<u64> {
        AbiOutcome::Ok(1)
    }
    extern "C" fn mode_emit(
        _: *mut c_void,
        _: AbiStr,
        _: StabbyOption<u64>,
        _: WireCodec,
        _: AbiBytes,
        _: StabbyOption<u64>,
    ) -> AbiFuture<()> {
        AbiFuture::ok(())
    }
    extern "C" fn mode_query(
        _: *mut c_void,
        _: AbiStr,
        _: StabbyOption<u64>,
        _: WireCodec,
        _: AbiBytes,
        _: StabbyOption<u64>,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        AbiFuture::ok(StabbyOption::None())
    }
    extern "C" fn mode_wf(
        _: *mut c_void,
        _: AbiStr,
        _: StabbyOption<u64>,
        _: WireCodec,
        _: AbiBytes,
        _: StabbyOption<u64>,
    ) -> AbiFuture<AbiEnvelope> {
        AbiFuture::err(make_err(AbiStatusCode::NotFound, "none"))
    }
    extern "C" fn mode_u64(data: *mut c_void) -> AbiOutcome<u64> {
        match unsafe { *(data as *const StubMode) } {
            StubMode::OkEmpty | StubMode::OkJsonOnly => AbiOutcome::Ok(1),
            StubMode::ErrNotFound | StubMode::ErrOther => {
                AbiOutcome::Err(make_err(AbiStatusCode::InvalidArg, "u64 err"))
            }
            StubMode::Panicked => AbiOutcome::Panicked(AbiStr::from("u64 panic")),
        }
    }
    extern "C" fn mode_iso(data: *mut c_void, _: AbiStr) -> AbiOutcome<*mut c_void> {
        match unsafe { *(data as *const StubMode) } {
            StubMode::OkEmpty | StubMode::OkJsonOnly => AbiOutcome::Ok(data),
            StubMode::ErrNotFound | StubMode::ErrOther => {
                AbiOutcome::Err(make_err(AbiStatusCode::InvalidArg, "iso"))
            }
            StubMode::Panicked => AbiOutcome::Panicked(AbiStr::from("iso panic")),
        }
    }
    extern "C" fn mode_realms(
        _: *mut c_void,
        _: StabbyVec<AbiRealmMapping>,
    ) -> AbiOutcome<*mut c_void> {
        AbiOutcome::Err(make_err(AbiStatusCode::InvalidArg, "realms"))
    }
    extern "C" fn mode_child_scope(_: *mut c_void) -> AbiOutcome<*mut c_void> {
        AbiOutcome::Err(make_err(AbiStatusCode::InvalidArg, "scope"))
    }
    extern "C" fn noop_drop_handle(_: *mut c_void, _: AbiHandleKind, _: u64) {}
    extern "C" fn noop_log(_: *mut c_void, _: LogLevel, _: AbiStr, _: AbiStr) {}
    extern "C" fn mode_clone(d: *mut c_void) -> *mut c_void {
        d
    }
    extern "C" fn noop_drop_host(_: *mut c_void) {}
    extern "C" fn mode_caller(_: *mut c_void) -> AbiOutcome<StabbyOption<AbiStr>> {
        AbiOutcome::Ok(StabbyOption::None())
    }
    extern "C" fn mode_perm(_: *mut c_void, _: AbiStr) -> bool {
        false
    }
    extern "C" fn mode_dir(data: *mut c_void, _: AbiContainerDirKind) -> AbiOutcome<AbiStr> {
        match unsafe { *(data as *const StubMode) } {
            StubMode::OkEmpty | StubMode::OkJsonOnly => AbiOutcome::Ok(AbiStr::from("/tmp/cordis")),
            StubMode::ErrNotFound | StubMode::ErrOther => {
                AbiOutcome::Err(make_err(AbiStatusCode::Unavailable, "none"))
            }
            StubMode::Panicked => AbiOutcome::Panicked(AbiStr::from("dir panic")),
        }
    }
    extern "C" fn mode_stream_open(_: *mut c_void, _: u32) -> AbiOutcome<AbiStreamPair> {
        AbiOutcome::Err(make_err(AbiStatusCode::Unavailable, "none"))
    }
    extern "C" fn mode_stream_send(
        data: *mut c_void,
        _: u64,
        _: WireCodec,
        _: AbiBytes,
    ) -> AbiFuture<()> {
        match unsafe { *(data as *const StubMode) } {
            StubMode::OkEmpty | StubMode::OkJsonOnly => AbiFuture::ok(()),
            StubMode::ErrNotFound | StubMode::ErrOther => {
                AbiFuture::err(make_err(AbiStatusCode::Cancelled, "closed"))
            }
            StubMode::Panicked => {
                AbiFuture::new(async { AbiOutcome::Panicked(AbiStr::from("send panic")) })
            }
        }
    }
    extern "C" fn mode_stream_recv(
        data: *mut c_void,
        _: u64,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        match unsafe { *(data as *const StubMode) } {
            StubMode::OkEmpty | StubMode::OkJsonOnly => AbiFuture::ok(StabbyOption::None()),
            StubMode::ErrNotFound | StubMode::ErrOther => {
                AbiFuture::err(make_err(AbiStatusCode::Cancelled, "closed"))
            }
            StubMode::Panicked => {
                AbiFuture::new(async { AbiOutcome::Panicked(AbiStr::from("recv panic")) })
            }
        }
    }
    extern "C" fn mode_stream_grant(data: *mut c_void, _: u64, _: u32) -> AbiOutcome<()> {
        mode_u64_op(data, 0)
    }
    extern "C" fn mode_export(_: *mut c_void, _: u64) -> AbiOutcome<u64> {
        AbiOutcome::Ok(1)
    }
    extern "C" fn mode_transfer(_: *mut c_void, _: u64, _: u64) -> AbiOutcome<()> {
        AbiOutcome::Ok(())
    }

    static MODE_VT: AbiHostVtable = AbiHostVtable {
        generation: mode_gen,
        register_effect: noop_eff,
        register_async_effect: noop_aeff,
        spawn_task: noop_spawn,
        provide_service: mode_provide,
        unpublish_service: mode_u64_op,
        lookup_native_service: mode_lookup,
        portable_service_codec_mask: mode_codec_mask,
        call_portable_service: mode_call_portable,
        list_portable_services: mode_list,
        observe_portable_services: mode_obs,
        unregister_portable_observer: mode_u64_op,
        register_event_listener: mode_reg_ev,
        unregister_event: mode_u64_op,
        event_codec_mask: mode_ev_mask,
        on_wire_prefix: mode_prefix,
        emit_event: mode_emit,
        query_event: mode_query,
        waterfall_event: mode_wf,
        new_service_realm: mode_u64,
        with_isolated_service: mode_iso,
        with_service_realms: mode_realms,
        scope: mode_u64,
        with_child_scope: mode_child_scope,
        drop_handle: noop_drop_handle,
        log: noop_log,
        clone_host: mode_clone,
        drop_host: noop_drop_host,
        caller_plugin_id: mode_caller,
        caller_has_permission: mode_perm,
        container_dir: mode_dir,
        stream_open: mode_stream_open,
        stream_send: mode_stream_send,
        stream_recv: mode_stream_recv,
        stream_grant: mode_stream_grant,
        stream_close: mode_u64_op,
        stream_prepare_export_rx: mode_export,
        stream_claim_rx: mode_transfer,
        stream_close_if_unclaimed: mode_transfer,
    };

    struct DummyPortableSvc;
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    impl cordis_core::Service for DummyPortableSvc {
        const NAME: &'static str = "sdk.dummy.portable";
    }
    impl crate::CordisService for DummyPortableSvc {
        const SERVICE_NAME: &'static str = "sdk.dummy.portable";
        const CONTRACT_FINGERPRINT: ContractFingerprint =
            ContractFingerprint::from_nonzero(match core::num::NonZeroU64::new(0x1234) {
                Some(v) => v,
                None => unreachable!(),
            });
        const PORTABLE_CODECS: CodecMask = CodecMask::from_codec(WireCodec::Rkyv);
    }

    for mode in [
        StubMode::OkEmpty,
        StubMode::OkJsonOnly,
        StubMode::ErrNotFound,
        StubMode::ErrOther,
        StubMode::Panicked,
    ] {
        let mut boxed_mode = mode;
        let host = unsafe {
            AbiHostContext::from_raw_parts((&raw mut boxed_mode).cast::<c_void>(), &MODE_VT)
        };
        let ctx = Context::from_stabby(host.clone());
        assert!(ctx.service::<DummyPortableSvc>().is_err());
        let mask_out = ctx.portable_service_codec_mask("svc");
        let dyn_call = block_on_ready(ctx.call_dynamic_portable(
            "svc",
            "m",
            WireCodec::Json,
            AbiBytes::from_slice(b"{}"),
        ));
        let realm_res = ctx.new_service_realm();
        let iso_res = ctx.with_isolated_service("svc");
        let data_res = ctx.data_dir();
        let cache_res = ctx.cache_dir();
        let tmp_res = ctx.tmp_dir();
        ctx.log(LogLevel::Error, "target", "err");
        ctx.log(LogLevel::Warn, "", "warn");
        ctx.log(LogLevel::Info, "target", "info");
        ctx.log(LogLevel::Debug, "target", "dbg");
        #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
        assert!(
            ctx.subscribe_wasm_event(
                "ev",
                crate::wasm_host::WasmEventRole::Observer,
                CodecMask::POLYGLOT,
                crate::wasm_host::WasmListenerFlags::default(),
                |_, _, _| Box::pin(async { Ok(None) }),
            )
            .is_err()
        );

        let tx =
            crate::stream::CordisStreamTx::<u32>::from_stabby(host.clone(), 1, WireCodec::Json);
        let send_res = block_on_ready(tx.send(7));
        let close_tx_res = tx.close();
        let rx =
            crate::stream::CordisStreamRx::<u32>::from_stabby(host.clone(), 2, WireCodec::Rkyv);
        let recv_res = block_on_ready(rx.recv());
        let arch_res = block_on_ready(rx.recv_archived());
        let grant_res = rx.grant(NonZeroU32::new(1).unwrap());
        let close_rx_res = rx.close();

        match mode {
            StubMode::OkEmpty | StubMode::OkJsonOnly => {
                if matches!(mode, StubMode::OkJsonOnly) {
                    assert_eq!(mask_out, CodecMask::from_codec(WireCodec::Json));
                } else {
                    assert_eq!(mask_out, CodecMask::EMPTY);
                }
                assert!(dyn_call.is_ok());
                assert!(realm_res.is_ok());
                assert!(iso_res.is_ok());
                assert!(data_res.is_ok());
                assert!(cache_res.is_ok());
                assert!(tmp_res.is_ok());
                let mut other_mode = StubMode::OkEmpty;
                let other_host = unsafe {
                    AbiHostContext::from_raw_parts((&raw mut other_mode).cast::<c_void>(), &MODE_VT)
                };
                let other_scope = Context::from_stabby(other_host).scope().unwrap();
                assert!(
                    block_on_ready(ctx.emit_wire_raw(
                        "ev",
                        crate::Routing::Scoped(other_scope),
                        WireCodec::Json,
                        AbiBytes::EMPTY,
                        None,
                    ))
                    .is_err()
                );
                #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
                {
                    let static_ctx = Context::from_core(cordis_core::Context::new());
                    static_ctx.log(LogLevel::Error, "", "e");
                    static_ctx.log(LogLevel::Warn, "t", "w");
                    static_ctx.log(LogLevel::Info, "t", "i");
                    static_ctx.log(LogLevel::Debug, "t", "d");
                    assert_eq!(
                        static_ctx.portable_service_codec_mask("svc"),
                        CodecMask::EMPTY
                    );
                    assert!(
                        block_on_ready(static_ctx.call_dynamic_portable(
                            "svc",
                            "m",
                            WireCodec::Json,
                            AbiBytes::EMPTY,
                        ))
                        .is_err()
                    );
                    let static_scope = static_ctx.scope().unwrap();
                    assert!(
                        block_on_ready(ctx.emit_wire_raw(
                            "ev",
                            crate::Routing::Scoped(static_scope),
                            WireCodec::Json,
                            AbiBytes::EMPTY,
                            None,
                        ))
                        .is_err()
                    );
                }
                assert!(send_res.is_ok());
                assert!(close_tx_res.is_ok());
                assert_eq!(recv_res.unwrap(), None);
                assert!(arch_res.unwrap().is_none());
                assert!(grant_res.is_ok());
                assert!(close_rx_res.is_ok());
            }
            StubMode::ErrNotFound | StubMode::ErrOther | StubMode::Panicked => {
                assert_eq!(mask_out, CodecMask::EMPTY);
                assert!(dyn_call.is_err());
                assert!(realm_res.is_err());
                assert!(iso_res.is_err());
                assert!(data_res.is_err());
                assert!(send_res.is_err());
                assert!(close_tx_res.is_err());
                assert!(recv_res.is_err());
                assert!(arch_res.is_err());
                assert!(grant_res.is_err());
                assert!(close_rx_res.is_err());
            }
        }
    }

    // Null host checks across context and stream handles.
    let null_host =
        unsafe { AbiHostContext::from_raw_parts(core::ptr::null_mut(), core::ptr::null()) };
    let null_ctx = Context::from_stabby(null_host.clone());
    assert_eq!(
        null_ctx.portable_service_codec_mask("svc"),
        CodecMask::EMPTY
    );
    assert!(
        block_on_ready(null_ctx.call_dynamic_portable(
            "svc",
            "m",
            WireCodec::Json,
            AbiBytes::EMPTY
        ))
        .is_err()
    );
    assert!(null_ctx.new_service_realm().is_err());
    assert!(null_ctx.data_dir().is_err());
    null_ctx.log(LogLevel::Info, "t", "noop");
    let null_tx =
        crate::stream::CordisStreamTx::<u32>::from_stabby(null_host.clone(), 1, WireCodec::Json);
    assert!(block_on_ready(null_tx.send(1)).is_err());
    assert!(null_tx.close().is_err());
    let null_rx = crate::stream::CordisStreamRx::<u32>::from_stabby(null_host, 1, WireCodec::Rkyv);
    assert!(block_on_ready(null_rx.recv()).is_err());
    assert!(block_on_ready(null_rx.recv_archived()).is_err());
    assert!(null_rx.grant(NonZeroU32::new(1).unwrap()).is_err());
    assert!(null_rx.close().is_err());
}
