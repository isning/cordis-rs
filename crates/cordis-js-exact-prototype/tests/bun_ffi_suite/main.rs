//! Boundary safety, 39-entrypoint adversarial corpus, double-panic `Drop`
//! containment, and reentrant callback lock-freedom suite for `bun_runtime`
//! and `bun_runtime::claims` (`cordis-js-exact-prototype`).



#![cfg(all(feature = "bun-catalog", target_os = "linux"))]

#[path = "../../../../tests/support/harness.rs"]
pub(crate) mod harness;
pub(crate) use harness::cordis_test;
#[path = "../bun_ffi_boundary_parts/portable_roundtrips.rs"]
mod portable_roundtrips;

#[path = "../bun_ffi_boundary_parts/capability_and_claims.rs"]
mod capability_and_claims;

#[path = "../bun_ffi_boundary_parts/double_panic_and_reentrancy.rs"]
mod double_panic_and_reentrancy;

use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_executor::embedded_bun::{Projection, ProjectionError, WorkerProjections};
use cordis_executor::{
    ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, PluginExecutor,
};
use cordis_js_exact_prototype::bun_ffi_boundary::{
    self as ffi, BunEventRemoveStatus, BunFfiTestHarness,
};
use parking_lot::Mutex;
use std::ffi::{CStr, CString, c_char};
use std::sync::Arc;

// =============================================================================
// 1. Runner & Rig
// =============================================================================

pub(crate) struct ProbeForeignExecutor {
    projections: Arc<WorkerProjections>,
    last_id: Arc<Mutex<Option<i32>>>,
}

impl ProbeForeignExecutor {
    pub(crate) fn new(projections: Arc<WorkerProjections>) -> (Arc<Self>, Arc<Mutex<Option<i32>>>) {
        let last_id = Arc::new(Mutex::new(None));
        (
            Arc::new(Self {
                projections,
                last_id: Arc::clone(&last_id),
            }),
            last_id,
        )
    }
}

pub(crate) struct ProbeForeignInstance {
    projections: Arc<WorkerProjections>,
    last_id: Arc<Mutex<Option<i32>>>,
    projection: Option<Projection>,
}

impl ForeignInstance for ProbeForeignInstance {
    type Error = ProjectionError;

    fn activate(&mut self, context: ForeignContext) -> ExecutorFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            let projection = self.projections.project(context)?;
            let id = projection.id();
            *self.last_id.lock() = Some(id);
            self.projection = Some(projection);
            Ok(())
        })
    }

    fn close(mut self) -> ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async move {
            drop(self.projection.take());
            Ok(())
        })
    }
}

impl PluginExecutor for ProbeForeignExecutor {
    type Config = ();
    type Definition = ();
    type Instance = ProbeForeignInstance;
    type Error = ProjectionError;

    fn prepare(&self, (): ()) -> Result<(), Self::Error> {
        Ok(())
    }

    fn instantiate(&self, (): ()) -> ExecutorFuture<'_, Result<Self::Instance, Self::Error>> {
        Box::pin(async move {
            Ok(ProbeForeignInstance {
                projections: Arc::clone(&self.projections),
                last_id: Arc::clone(&self.last_id),
                projection: None,
            })
        })
    }
}

pub(crate) async fn spawn_projected_instance(
    root: &Context,
    projections: &Arc<WorkerProjections>,
    name: &'static str,
) -> (cordis_core::FiberHandle, i32) {
    let (exec, last_id) = ProbeForeignExecutor::new(Arc::clone(projections));
    let plugin = ForeignPlugin::new(name, exec);
    let input = plugin.prepare(()).expect("prepare probe plugin");
    let handle = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .expect("spawn projected foreign instance");
    let id = last_id.lock().expect("projection id recorded");
    (handle, id)
}

/// Dedicated OS thread simulating the thread-affine Bun Worker thread while
/// entering the active Tokio runtime handle so `detach_completion` tasks run
/// on the `cordis_test!` runtime under both 1-worker and 2-worker passes.
pub(crate) struct WorkerThreadRig {
    tid: std::thread::ThreadId,
    tx: std::sync::mpsc::Sender<Box<dyn FnOnce() + Send>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl WorkerThreadRig {
    pub(crate) fn spawn() -> Self {
        let rt_handle = tokio::runtime::Handle::current();
        let (tx, rx) = std::sync::mpsc::channel::<Box<dyn FnOnce() + Send>>();
        let join = std::thread::Builder::new()
            .name("bun-ffi-test-worker".into())
            .spawn(move || {
                let _enter = rt_handle.enter();
                while let Ok(job) = rx.recv() {
                    job();
                }
            })
            .expect("spawn bun-ffi-test-worker");
        let tid = join.thread().id();
        Self {
            tid,
            tx,
            join: Some(join),
        }
    }

    pub(crate) fn pump_handle(
        &self,
    ) -> (
        std::thread::ThreadId,
        std::sync::mpsc::Sender<Box<dyn FnOnce() + Send>>,
    ) {
        (self.tid, self.tx.clone())
    }

    pub(crate) async fn run<R: Send + 'static>(&self, f: impl FnOnce() -> R + Send + 'static) -> R {
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(Box::new(move || {
                let _ = done_tx.send(f());
            }))
            .expect("worker thread alive");
        done_rx.await.expect("worker job completed")
    }

    pub(crate) fn shutdown(mut self) {
        portable_roundtrips::clear_active_worker_pump();
        drop(self.tx);
        if let Some(join) = self.join.take() {
            join.join().expect("join bun-ffi-test-worker");
        }
    }
}

pub(crate) unsafe fn read_and_free_json(ptr: *mut c_char) -> serde_json::Value {
    assert!(!ptr.is_null(), "expected non-null FFI JSON CString pointer");
    // SAFETY: `ptr` was allocated by `portable_json` via `CString::into_raw`.
    let text = unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .expect("valid UTF-8 JSON")
        .to_owned();
    // SAFETY: Releases the Rust-allocated `CString` via `WorkerProjections::release_fiber_metadata`.
    unsafe { WorkerProjections::release_fiber_metadata(ptr) };
    serde_json::from_str(&text).expect("valid JSON payload")
}

pub(crate) fn nested_json_array(depth: usize) -> CString {
    let mut s = String::with_capacity(depth * 2 + 1);
    for _ in 0..depth {
        s.push('[');
    }
    s.push('0');
    for _ in 0..depth {
        s.push(']');
    }
    CString::new(s).expect("nested JSON CString")
}

// =============================================================================
// 3. Boundary & Adversarial Table (All 39 `extern "C" fn` Entrypoints)
// =============================================================================

#[derive(Clone, Copy)]
enum AdversarialKind {
    NullAndZeroHandles,
    NegativeSignedHandles,
    Depth65JsonRejection,
    UnterminatedOversizeBuffer,
    UnboundWorkerThread,
}

struct BunFfiAdversarialCase {
    name: &'static str,
    kind: AdversarialKind,
}

const ADVERSARIAL_CASES: &[BunFfiAdversarialCase] = &[
    BunFfiAdversarialCase {
        name: "null_pointers_and_zero_handles_fail_closed_across_all_39_entrypoints",
        kind: AdversarialKind::NullAndZeroHandles,
    },
    BunFfiAdversarialCase {
        name: "negative_signed_handles_fail_closed_without_sign_extension",
        kind: AdversarialKind::NegativeSignedHandles,
    },
    BunFfiAdversarialCase {
        name: "json_nesting_depth_65_rejected_across_all_16_json_entrypoints",
        kind: AdversarialKind::Depth65JsonRejection,
    },
    BunFfiAdversarialCase {
        name: "unterminated_oversize_buffers_rejected_by_bounded_cstr_scanner",
        kind: AdversarialKind::UnterminatedOversizeBuffer,
    },
    BunFfiAdversarialCase {
        name: "unbound_worker_tls_rejects_every_operation_cleanly",
        kind: AdversarialKind::UnboundWorkerThread,
    },
];

pub(crate) extern "C" fn noop_interrupt() {}
pub(crate) extern "C" fn noop_managed_reply(_req: i32, _ok: i32) {}
pub(crate) extern "C" fn noop_portable_reply(_req: i32) {}
pub(crate) extern "C" fn noop_provider_wake(_op: u8, _id: u32) {}

fn assert_adversarial_pass(
    case: &BunFfiAdversarialCase,
    harness: &BunFfiTestHarness,
    live_instance: i32,
    unterminated_16m: &[c_char],
) {
    let valid_json = c"{}";
    let depth_65 = nested_json_array(65);

    let (req, inst, listener, provider, u_handle, ptr_arg): (
        i32,
        i32,
        i32,
        i32,
        u32,
        *const c_char,
    ) = match case.kind {
        AdversarialKind::NullAndZeroHandles => (0, 0, 0, 0, 0, std::ptr::null()),
        AdversarialKind::NegativeSignedHandles => (-1, i32::MIN, -7, -99, 0, valid_json.as_ptr()),
        AdversarialKind::Depth65JsonRejection => (1, live_instance, 1, 1, 1, depth_65.as_ptr()),
        AdversarialKind::UnterminatedOversizeBuffer => {
            (1, live_instance, 1, 1, 1, unterminated_16m.as_ptr())
        }
        AdversarialKind::UnboundWorkerThread => {
            ffi::unbind_current_thread();
            (1, live_instance, 1, 1, 1, valid_json.as_ptr())
        }
    };

    let cursor_before = harness.handle_cursor();

    assert_eq!(
        ffi::configure_interrupt(0, Some(noop_interrupt)),
        0,
        "{}",
        case.name
    );
    assert_eq!(
        ffi::configure_interrupt(u32::MAX, Some(noop_interrupt)),
        0,
        "{}",
        case.name
    );
    assert_eq!(
        ffi::configure_interrupt(harness.runtime_id(), None),
        0,
        "{}",
        case.name
    );
    ffi::detach_interrupt(0);
    ffi::detach_interrupt(u32::MAX);
    ffi::fence_worker(0);
    ffi::fence_worker(u32::MAX);
    assert_eq!(ffi::register(0), -1, "{}", case.name);
    assert_eq!(ffi::register(u32::MAX), -1, "{}", case.name);
    assert_eq!(ffi::register(harness.runtime_id()), -1, "{}", case.name);

    if matches!(case.kind, AdversarialKind::NegativeSignedHandles) {
        assert_eq!(
            unsafe { ffi::publish_package_reply(ptr_arg) },
            1,
            "{}",
            case.name
        );
        assert!(harness.take_package_reply().is_some(), "{}", case.name);
    } else {
        assert_eq!(
            unsafe { ffi::publish_package_reply(ptr_arg) },
            0,
            "{}",
            case.name
        );
    }
    if matches!(case.kind, AdversarialKind::NullAndZeroHandles) {
        assert_eq!(ffi::configure_managed_reply(None), 0, "{}", case.name);
    } else if matches!(case.kind, AdversarialKind::UnboundWorkerThread) {
        assert_eq!(
            ffi::configure_managed_reply(Some(noop_managed_reply)),
            0,
            "{}",
            case.name
        );
    }
    ffi::detach_managed_reply();
    assert_eq!(
        unsafe { ffi::update_managed(req, ptr_arg) },
        0,
        "{}",
        case.name
    );

    ffi::configure_portable_reply(None);
    if matches!(case.kind, AdversarialKind::UnboundWorkerThread) {
        ffi::configure_portable_reply(Some(noop_portable_reply));
        ffi::detach_portable_reply();
    }
    assert!(ffi::take_portable_reply(req).is_null(), "{}", case.name);
    if !matches!(
        case.kind,
        AdversarialKind::Depth65JsonRejection | AdversarialKind::UnterminatedOversizeBuffer
    ) {
        ffi::retire_portable_references(inst);
    }
    ffi::configure_portable_provider(None);
    assert!(
        unsafe { ffi::provide_portable(inst, provider, ptr_arg) }.is_null(),
        "{}",
        case.name
    );
    assert!(
        ffi::take_portable_provider_call(req).is_null(),
        "{}",
        case.name
    );
    unsafe { ffi::finish_portable_provider_call(req, ptr_arg) };
    assert!(
        unsafe { ffi::resolve_portable(inst, ptr_arg) }.is_null(),
        "{}",
        case.name
    );
    assert_eq!(
        unsafe { ffi::invoke_portable(req, u_handle, ptr_arg) },
        0,
        "{}",
        case.name
    );

    assert!(
        unsafe { ffi::register_portable_event(inst, listener, 0, ptr_arg) }.is_null(),
        "{}",
        case.name
    );
    assert!(
        unsafe { ffi::register_portable_event(live_instance, 9, 4, valid_json.as_ptr()) }.is_null(),
        "out-of-range event kind 4"
    );
    assert!(
        unsafe { ffi::register_portable_event(live_instance, 9, -1, valid_json.as_ptr()) }
            .is_null(),
        "negative event kind -1"
    );
    assert_eq!(
        ffi::remove_portable_event(inst, listener),
        BunEventRemoveStatus::StaleRegistration as u8,
        "{}",
        case.name
    );
    assert_eq!(
        unsafe { ffi::query_portable_event(req, inst, ptr_arg) },
        0,
        "{}",
        case.name
    );
    assert_eq!(
        unsafe { ffi::start_portable_waterfall(req, inst, ptr_arg) },
        0,
        "{}",
        case.name
    );
    assert_eq!(
        unsafe { ffi::resume_portable_waterfall(req, req, ptr_arg) },
        0,
        "{}",
        case.name
    );
    assert_eq!(
        unsafe { ffi::call_portable_next(req, req, ptr_arg) },
        0,
        "{}",
        case.name
    );
    assert_eq!(
        ffi::consume_event_failure_receipt(inst, u_handle),
        0,
        "{}",
        case.name
    );
    ffi::acknowledge_provider_retirement(provider);

    assert!(
        unsafe { ffi::issue_capability(inst, provider, ptr_arg) }.is_null(),
        "{}",
        case.name
    );
    assert!(
        unsafe { ffi::move_capability(inst, u_handle, ptr_arg) }.is_null(),
        "{}",
        case.name
    );
    assert!(
        ffi::borrow_capability(inst, u_handle).is_null(),
        "{}",
        case.name
    );
    ffi::drop_capability_ref(u_handle);
    assert_eq!(
        unsafe { ffi::invoke_capability(req, u_handle, ptr_arg) },
        0,
        "{}",
        case.name
    );
    assert_eq!(ffi::release_capability(req, u_handle), 0, "{}", case.name);
    assert!(
        ffi::open_capability_stream(u_handle, 4).is_null(),
        "{}",
        case.name
    );
    assert_eq!(
        unsafe { ffi::send_capability_stream(req, u_handle, ptr_arg) },
        0,
        "{}",
        case.name
    );
    assert!(
        ffi::grant_capability_stream(u_handle, 4).is_null(),
        "{}",
        case.name
    );
    assert_eq!(
        ffi::receive_capability_stream(req, u_handle),
        0,
        "{}",
        case.name
    );
    assert_eq!(ffi::close_capability_stream(req, 0, 1), 0, "{}", case.name);
    assert_eq!(ffi::close_capability_stream(req, 1, 0), 0, "{}", case.name);
    assert_eq!(
        ffi::close_capability_stream(req, u_handle, u_handle),
        0,
        "{}",
        case.name
    );
    assert_eq!(ffi::close_capability_receiver(req, 0), 0, "{}", case.name);
    assert_eq!(
        ffi::close_capability_receiver(req, u_handle),
        0,
        "{}",
        case.name
    );
    assert_eq!(
        unsafe { ffi::invoke_with_claims(req, u_handle, ptr_arg) },
        0,
        "{}",
        case.name
    );

    assert_eq!(
        harness.handle_cursor(),
        cursor_before,
        "adversarial case `{}` burned monotonic handles",
        case.name
    );
    assert!(
        harness.portable_counts().is_zero(),
        "adversarial case `{}` left non-zero portable state: {:?}",
        case.name,
        harness.portable_counts()
    );

    if matches!(case.kind, AdversarialKind::UnboundWorkerThread) {
        harness.bind_managed_tls_on_current_thread();
    }
}

cordis_test!(
    async fn all_39_bun_c_ffi_entrypoints_reject_adversarial_inputs_with_zero_handle_burn() {
        let root = Context::new();
        let harness = Arc::new(BunFfiTestHarness::new());
        let worker = WorkerThreadRig::spawn();

        let runtime_id = harness.runtime_id();
        assert_eq!(worker.run(move || ffi::register(runtime_id)).await, 0);

        let (fiber, instance_id) =
            spawn_projected_instance(&root, harness.projections(), "bun/adversarial-probe").await;

        let harness_run = Arc::clone(&harness);
        worker
            .run(move || {
                let unterminated = vec![b'[' as c_char; 16 * 1024 * 1024 + 16];
                for case in ADVERSARIAL_CASES {
                    assert_adversarial_pass(case, &harness_run, instance_id, &unterminated);
                }
            })
            .await;

        fiber.dispose().await.expect("dispose probe fiber");
        worker.shutdown();
    }
);
