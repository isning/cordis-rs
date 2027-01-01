//! `EmbeddedBunDriver`: Layer-3 `BackendConformanceDriver` implementation
//! exercising [`cordis_backend_bun::bun_ffi_boundary`], [`WorkerProjections`],
//! and [`BunFfiTestHarness`] on a dedicated thread-affine worker thread.

#![cfg(target_os = "linux")]

use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString, c_char};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use cordis_backend_bun::bun_ffi_boundary::{self as ffi, BunFfiTestHarness};
use cordis_backend_bun::embedded_bun::{Projection, ProjectionError, WorkerProjections};
use cordis_core::logger::{Exporter, LogRecord};
use cordis_core::{Context, FiberState, Plugin, PreparedChange, PreparedPlugin};
use cordis_foreign::{
    ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, PluginExecutor,
};
use cordis_plugin_abi::v1::AbiStatusCode;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::conformance_driver::{BackendConformanceDriver, ConformanceFuture, StatusRoundtripCase};
use super::harness::RaceBarrier;

type WorkerJob = Box<dyn FnOnce() + Send>;
type WorkerJobSender = std::sync::mpsc::Sender<WorkerJob>;
type WorkerPump = (std::thread::ThreadId, WorkerJobSender);

static ACTIVE_PUMP: OnceLock<Mutex<Option<WorkerPump>>> = OnceLock::new();
static PORTABLE_REPLIES: OnceLock<Mutex<HashMap<i32, oneshot::Sender<Value>>>> = OnceLock::new();
static PROVIDER_WAKES: OnceLock<Mutex<VecDeque<(u8, u32)>>> = OnceLock::new();

fn active_pump() -> &'static Mutex<Option<WorkerPump>> {
    ACTIVE_PUMP.get_or_init(|| Mutex::new(None))
}

fn portable_replies() -> &'static Mutex<HashMap<i32, oneshot::Sender<Value>>> {
    PORTABLE_REPLIES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn provider_wakes() -> &'static Mutex<VecDeque<(u8, u32)>> {
    PROVIDER_WAKES.get_or_init(|| Mutex::new(VecDeque::new()))
}

unsafe fn read_and_free_json(ptr: *mut c_char) -> Value {
    assert!(!ptr.is_null(), "expected non-null Bun FFI JSON pointer");
    let text = unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .expect("UTF-8 Bun FFI JSON")
        .to_owned();
    unsafe { WorkerProjections::release_fiber_metadata(ptr) };
    serde_json::from_str(&text).expect("valid Bun FFI JSON")
}

fn c_json(value: &Value) -> CString {
    CString::new(serde_json::to_vec(value).expect("serialize JSON")).expect("CString JSON")
}

fn nested_json_array(depth: usize) -> CString {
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

fn take_and_deliver_reply(request: i32) {
    let raw = ffi::take_portable_reply(request);
    if !raw.is_null() {
        let value = unsafe { read_and_free_json(raw) };
        if let Some(tx) = portable_replies().lock().remove(&request) {
            let _ = tx.send(value);
        }
    }
}

extern "C" fn on_portable_reply(request: i32) {
    let pump = active_pump().lock().clone();
    match pump {
        Some((tid, _)) if std::thread::current().id() == tid => take_and_deliver_reply(request),
        Some((_, tx)) => {
            let _ = tx.send(Box::new(move || take_and_deliver_reply(request)));
        }
        None => {}
    }
}

extern "C" fn on_provider_wake(op: u8, id: u32) {
    provider_wakes().lock().push_back((op, id));
    if op == 1 {
        let pump = active_pump().lock().clone();
        match pump {
            Some((tid, _)) if std::thread::current().id() == tid => {
                ffi::acknowledge_provider_retirement(id as i32);
            }
            Some((_, tx)) => {
                let _ = tx.send(Box::new(move || {
                    ffi::acknowledge_provider_retirement(id as i32);
                }));
            }
            None => {}
        }
    }
}

async fn next_provider_call_id() -> u32 {
    for _ in 0..500 {
        let found = {
            let mut q = provider_wakes().lock();
            loop {
                match q.pop_front() {
                    Some((0, call_id)) => break Some(call_id),
                    Some(_) => continue,
                    None => break None,
                }
            }
        };
        if let Some(id) = found {
            return id;
        }
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    panic!("timed out waiting for Bun portable provider wake");
}

struct BunWorkerRig {
    tid: std::thread::ThreadId,
    tx: Mutex<Option<WorkerJobSender>>,
    join: Mutex<Option<std::thread::JoinHandle<()>>>,
    harness: Arc<BunFfiTestHarness>,
}

impl BunWorkerRig {
    async fn start() -> Arc<Self> {
        let harness = Arc::new(BunFfiTestHarness::new());
        let rt_handle = tokio::runtime::Handle::current();
        let (tx, rx) = std::sync::mpsc::channel::<Box<dyn FnOnce() + Send>>();
        let join = std::thread::Builder::new()
            .name("bun-conformance-worker".into())
            .spawn(move || {
                let _enter = rt_handle.enter();
                while let Ok(job) = rx.recv() {
                    job();
                }
            })
            .expect("spawn bun-conformance-worker");
        let tid = join.thread().id();
        portable_replies().lock().clear();
        provider_wakes().lock().clear();
        *active_pump().lock() = Some((tid, tx.clone()));
        let rig = Arc::new(Self {
            tid,
            tx: Mutex::new(Some(tx)),
            join: Mutex::new(Some(join)),
            harness: Arc::clone(&harness),
        });
        let rid = harness.runtime_id();
        let rc = rig
            .run(move || {
                let rc = ffi::register(rid);
                ffi::configure_portable_reply(Some(on_portable_reply));
                ffi::configure_portable_provider(Some(on_provider_wake));
                rc
            })
            .await;
        assert_eq!(rc, 0);
        rig
    }

    async fn run<R: Send + 'static>(&self, f: impl FnOnce() -> R + Send + 'static) -> R {
        let _ = self.tid;
        let (done_tx, done_rx) = oneshot::channel();
        let tx = self.tx.lock().as_ref().expect("bun worker open").clone();
        tx.send(Box::new(move || {
            let _ = done_tx.send(f());
        }))
        .expect("bun worker alive");
        done_rx.await.expect("bun worker task completed")
    }

    async fn shutdown(&self) {
        self.run(|| {
            ffi::detach_portable_reply();
            ffi::configure_portable_provider(None);
            ffi::detach_managed_reply();
            ffi::unbind_current_thread();
        })
        .await;
        *active_pump().lock() = None;
        portable_replies().lock().clear();
        provider_wakes().lock().clear();
        drop(self.tx.lock().take());
        let join = self.join.lock().take();
        if let Some(join) = join {
            join.join().expect("join bun-conformance-worker");
        }
    }
}

struct ProjectedBunExecutor {
    projections: Arc<WorkerProjections>,
    last_id: Arc<Mutex<Option<i32>>>,
}

struct ProjectedBunInstance {
    projections: Arc<WorkerProjections>,
    last_id: Arc<Mutex<Option<i32>>>,
    projection: Option<Projection>,
}

impl ForeignInstance for ProjectedBunInstance {
    type Error = ProjectionError;

    fn activate(&mut self, context: ForeignContext) -> ExecutorFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            let proj = self.projections.project(context)?;
            *self.last_id.lock() = Some(proj.id());
            self.projection = Some(proj);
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

impl PluginExecutor for ProjectedBunExecutor {
    type Config = u32;
    type Definition = u32;
    type Instance = ProjectedBunInstance;
    type Error = ProjectionError;

    fn prepare(&self, cfg: u32) -> Result<u32, Self::Error> {
        Ok(cfg)
    }

    fn instantiate(&self, _def: u32) -> ExecutorFuture<'_, Result<Self::Instance, Self::Error>> {
        Box::pin(async move {
            Ok(ProjectedBunInstance {
                projections: Arc::clone(&self.projections),
                last_id: Arc::clone(&self.last_id),
                projection: None,
            })
        })
    }
}

async fn spawn_projected(
    root: &Context,
    projections: &Arc<WorkerProjections>,
    name: &'static str,
) -> (
    cordis_core::FiberHandle,
    Arc<ProjectedBunExecutor>,
    Arc<Mutex<Option<i32>>>,
    i32,
) {
    let last_id = Arc::new(Mutex::new(None));
    let exec = Arc::new(ProjectedBunExecutor {
        projections: Arc::clone(projections),
        last_id: Arc::clone(&last_id),
    });
    let plugin = ForeignPlugin::new(name, Arc::clone(&exec));
    let input = plugin.prepare(1).unwrap();
    let handle = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .expect("spawn projected Bun instance");
    let inst_id = last_id.lock().expect("projection id assigned");
    (handle, exec, last_id, inst_id)
}

fn contract_desc(service: &str, schema_byte: u8) -> Value {
    json!({
        "service": service,
        "namespace": "cordis.conformance",
        "package": "embedded-bun",
        "interface": "ConfV1",
        "version": "1.0.0",
        "schemaSha256": vec![schema_byte; 32],
    })
}

fn event_desc(event: &str) -> Value {
    let pkt = json!({
        "namespace": "cordis.conformance",
        "package": "embedded-bun",
        "interface": "ConfEventV1",
        "version": "1.0.0",
        "schemaSha256": vec![0x33_u8; 32],
    });
    json!({
        "event": event,
        "args": pkt,
        "output": pkt,
    })
}

#[derive(Default)]
struct BunLogCollector {
    messages: Mutex<Vec<String>>,
}

impl Exporter for BunLogCollector {
    fn export(&self, record: &LogRecord) {
        self.messages.lock().push(record.text().to_owned());
    }
}

pub struct EmbeddedBunDriver {
    req_seq: AtomicUsize,
    shared_rig: Mutex<Option<Arc<BunWorkerRig>>>,
}

impl EmbeddedBunDriver {
    pub const fn new() -> Self {
        Self {
            req_seq: AtomicUsize::new(1000),
            shared_rig: Mutex::new(None),
        }
    }

    fn next_req_id(&self) -> i32 {
        self.req_seq.fetch_add(1, Ordering::Relaxed) as i32
    }

    async fn ensure_rig(&self) -> Arc<BunWorkerRig> {
        let existing = self.shared_rig.lock().clone();
        if let Some(rig) = existing {
            return rig;
        }
        let started = BunWorkerRig::start().await;
        *self.shared_rig.lock() = Some(Arc::clone(&started));
        started
    }

    pub async fn shutdown(&self) {
        let taken = self.shared_rig.lock().take();
        if let Some(rig) = taken {
            rig.shutdown().await;
        }
    }
}

impl BackendConformanceDriver for EmbeddedBunDriver {
    fn backend_name(&self) -> &'static str {
        "embedded-bun"
    }

    fn verify_lifecycle_transitions_and_restart(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let rig = self.ensure_rig().await;

            let root = Context::new();
            let (handle, exec, last_id, inst_v1) =
                spawn_projected(&root, rig.harness.projections(), "bun.conf.lifecycle").await;
            assert_eq!(handle.state(), FiberState::Active);

            rig.run(move || {
                let desc = c_json(&contract_desc("bun.conf.svc", 0x42));
                let pub_res =
                    unsafe { read_and_free_json(ffi::provide_portable(inst_v1, 1, desc.as_ptr())) };
                assert_eq!(pub_res["status"], "ok");
            })
            .await;

            handle.restart().await.expect("restart projected Bun fiber");
            assert_eq!(handle.state(), FiberState::Active);

            let update_plugin = ForeignPlugin::new("bun.conf.lifecycle", exec);
            let update_input = update_plugin.prepare(2).unwrap();
            handle
                .update(PreparedChange::from_input::<
                    ForeignPlugin<ProjectedBunExecutor>,
                >(update_input))
                .await
                .expect("update projected Bun fiber");
            assert_eq!(handle.state(), FiberState::Active);
            let inst_v3 = last_id.lock().expect("updated projection id");
            assert_ne!(inst_v3, inst_v1);

            handle.dispose().await.expect("dispose projected Bun fiber");
            assert_eq!(handle.state(), FiberState::Disposed);
            assert!(rig.harness.portable_counts().is_zero());
        })
    }

    fn verify_concurrent_close_at_race_barrier_prevents_late_publication(
        &self,
    ) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let rig = self.ensure_rig().await;

            let root = Context::new();
            let (prov_fiber, _, _, prov_inst) =
                spawn_projected(&root, rig.harness.projections(), "bun.conf.race.prov").await;
            let (cons_fiber, _, _, cons_inst) =
                spawn_projected(&root, rig.harness.projections(), "bun.conf.race.cons").await;

            let ref_id = rig
                .run(move || {
                    let desc = c_json(&contract_desc("bun.conf.race.svc", 0x51));
                    let pub_res = unsafe {
                        read_and_free_json(ffi::provide_portable(prov_inst, 9, desc.as_ptr()))
                    };
                    assert_eq!(pub_res["status"], "ok");
                    let res = unsafe {
                        read_and_free_json(ffi::resolve_portable(cons_inst, desc.as_ptr()))
                    };
                    assert_eq!(res["status"], "ok");
                    res["reference"].as_u64().unwrap() as u32
                })
                .await;

            let req_id = self.next_req_id();
            let (tx, rx) = oneshot::channel();
            portable_replies().lock().insert(req_id, tx);
            rig.run(move || {
                let pkt = c_json(&json!({"root": 0, "nodes": [{"kind": "unit"}]}));
                assert_eq!(
                    unsafe { ffi::invoke_portable(req_id, ref_id, pkt.as_ptr()) },
                    1
                );
            })
            .await;

            let call_id = next_provider_call_id().await;
            let barrier = RaceBarrier::new("bun_conformance_close_race");
            let b_wait = barrier.clone();
            let wait_task = tokio::spawn(async move {
                b_wait.arrive_and_wait().await;
            });
            barrier.wait_arrived().await;

            let dispose_task = tokio::spawn(async move {
                prov_fiber.dispose().await.unwrap();
            });
            barrier.release();
            wait_task.await.unwrap();

            rig.run(move || {
                let ptr = ffi::take_portable_provider_call(call_id as i32);
                if !ptr.is_null() {
                    let _ = unsafe { read_and_free_json(ptr) };
                    let out = c_json(&json!({
                        "status": "ok",
                        "packet": {"root": 0, "nodes": [{"kind": "unit"}]}
                    }));
                    unsafe { ffi::finish_portable_provider_call(call_id as i32, out.as_ptr()) };
                }
            })
            .await;

            let reply = rx.await.expect("portable reply settled");
            assert!(reply["status"] == "ok" || reply["status"] == "error");
            dispose_task.await.unwrap();
            rig.run(move || ffi::retire_portable_references(cons_inst))
                .await;
            cons_fiber.dispose().await.unwrap();
            assert!(rig.harness.portable_counts().is_zero());
        })
    }

    fn verify_contract_fingerprint_mismatch_rejected(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let rig = self.ensure_rig().await;

            let root = Context::new();
            let (prov_fiber, _, _, prov_inst) =
                spawn_projected(&root, rig.harness.projections(), "bun.conf.fp.prov").await;
            let (cons_fiber, _, _, cons_inst) =
                spawn_projected(&root, rig.harness.projections(), "bun.conf.fp.cons").await;

            rig.run(move || {
                let prov_desc = c_json(&contract_desc("bun.conf.fp.svc", 0x11));
                let pub_res = unsafe {
                    read_and_free_json(ffi::provide_portable(prov_inst, 3, prov_desc.as_ptr()))
                };
                assert_eq!(pub_res["status"], "ok");

                let wrong_desc = c_json(&contract_desc("bun.conf.fp.svc", 0x22));
                let res = unsafe {
                    read_and_free_json(ffi::resolve_portable(cons_inst, wrong_desc.as_ptr()))
                };
                assert_eq!(
                    res["status"], "error",
                    "mismatched schemaSha256 must fail closed across Bun FFI"
                );
            })
            .await;

            cons_fiber.dispose().await.unwrap();
            prov_fiber.dispose().await.unwrap();
        })
    }

    fn verify_status_bijection_case<'a>(
        &'a self,
        case: &'a StatusRoundtripCase,
    ) -> ConformanceFuture<'a> {
        Box::pin(async move {
            let rig = self.ensure_rig().await;

            let root = Context::new();
            let (prov_fiber, _, _, prov_inst) =
                spawn_projected(&root, rig.harness.projections(), "bun.status.prov").await;
            let (cons_fiber, _, _, cons_inst) =
                spawn_projected(&root, rig.harness.projections(), "bun.status.cons").await;

            let ref_id = rig
                .run(move || {
                    let desc = c_json(&contract_desc("bun.status.svc", 0x77));
                    let pub_res = unsafe {
                        read_and_free_json(ffi::provide_portable(prov_inst, 5, desc.as_ptr()))
                    };
                    assert_eq!(pub_res["status"], "ok");
                    let res = unsafe {
                        read_and_free_json(ffi::resolve_portable(cons_inst, desc.as_ptr()))
                    };
                    assert_eq!(res["status"], "ok");
                    res["reference"].as_u64().unwrap() as u32
                })
                .await;

            let req_id = self.next_req_id();
            let (tx, rx) = oneshot::channel();
            portable_replies().lock().insert(req_id, tx);
            rig.run(move || {
                let pkt = c_json(&json!({"root": 0, "nodes": [{"kind": "unit"}]}));
                assert_eq!(
                    unsafe { ffi::invoke_portable(req_id, ref_id, pkt.as_ptr()) },
                    1
                );
            })
            .await;

            let call_id = next_provider_call_id().await;
            let is_ok = case.status == AbiStatusCode::Ok;
            let expected_code = case.expected_default_code;
            rig.run(move || {
                let _ =
                    unsafe { read_and_free_json(ffi::take_portable_provider_call(call_id as i32)) };
                let out = if is_ok {
                    c_json(&json!({
                        "status": "ok",
                        "packet": {"root": 0, "nodes": [{"kind": "text", "value": "ok"}]}
                    }))
                } else {
                    c_json(&json!({
                        "status": "error",
                        "code": expected_code,
                        "message": "bun status roundtrip"
                    }))
                };
                unsafe { ffi::finish_portable_provider_call(call_id as i32, out.as_ptr()) };
            })
            .await;

            let reply = rx.await.expect("status roundtrip reply");
            if is_ok {
                assert_eq!(reply["status"], "ok");
                assert_eq!(reply["packet"]["nodes"][0]["value"], "ok");
            } else {
                assert_eq!(reply["status"], "error");
                assert_eq!(reply["error"]["code"], expected_code);
            }

            rig.run(move || ffi::retire_portable_references(cons_inst))
                .await;
            cons_fiber.dispose().await.unwrap();
            prov_fiber.dispose().await.unwrap();
        })
    }

    fn verify_outbound_emit_and_log(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let rig = self.ensure_rig().await;

            let root = Context::new();
            let collector = Arc::new(BunLogCollector::default());
            let exp_reg = root.add_exporter(collector.clone()).unwrap();
            root.logger().info("bun-driver-log-canary");

            let (prov_fiber, _, _, prov_inst) =
                spawn_projected(&root, rig.harness.projections(), "bun.ev.prov").await;
            let (cons_fiber, _, _, cons_inst) =
                spawn_projected(&root, rig.harness.projections(), "bun.ev.cons").await;

            rig.run(move || {
                let ev = c_json(&event_desc("bun.conf.ping"));
                let reg = unsafe {
                    read_and_free_json(ffi::register_portable_event(prov_inst, 41, 0, ev.as_ptr()))
                };
                assert_eq!(reg["status"], "ok");
            })
            .await;

            let req_id = self.next_req_id();
            let (tx, rx) = oneshot::channel();
            portable_replies().lock().insert(req_id, tx);
            rig.run(move || {
                let q = c_json(&json!([
                    event_desc("bun.conf.ping"),
                    {"root": 0, "nodes": [{"kind": "text", "value": "hello"}]}
                ]));
                assert_eq!(
                    unsafe { ffi::query_portable_event(req_id, cons_inst, q.as_ptr()) },
                    1
                );
            })
            .await;

            let call_id = next_provider_call_id().await;
            rig.run(move || {
                let _ =
                    unsafe { read_and_free_json(ffi::take_portable_provider_call(call_id as i32)) };
                let ans = c_json(&json!({
                    "status": "ok",
                    "packet": {"root": 0, "nodes": [{"kind": "text", "value": "pong"}]}
                }));
                unsafe { ffi::finish_portable_provider_call(call_id as i32, ans.as_ptr()) };
            })
            .await;

            let reply = rx.await.unwrap();
            assert_eq!(reply["status"], "answer");
            assert_eq!(reply["packet"]["nodes"][0]["value"], "pong");
            assert!(
                collector
                    .messages
                    .lock()
                    .iter()
                    .any(|m| m.contains("bun-driver-log-canary"))
            );

            cons_fiber.dispose().await.unwrap();
            prov_fiber.dispose().await.unwrap();
            let _ = exp_reg.remove();
        })
    }

    fn verify_nesting_depth_64_accepted_and_65_rejected(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let rig = self.ensure_rig().await;
            let harness = Arc::clone(&rig.harness);

            rig.run(move || {
                let ok_64 = nested_json_array(64);
                assert_eq!(unsafe { ffi::publish_package_reply(ok_64.as_ptr()) }, 1);
                assert!(harness.take_package_reply().is_some());

                let bad_65 = nested_json_array(65);
                assert_eq!(unsafe { ffi::publish_package_reply(bad_65.as_ptr()) }, 0);
                assert!(harness.take_package_reply().is_none());
            })
            .await;
        })
    }

    fn verify_panic_and_trap_containment(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let rig = self.ensure_rig().await;
            let harness = Arc::clone(&rig.harness);

            rig.run(move || {
                assert_eq!(unsafe { ffi::publish_package_reply(std::ptr::null()) }, 0);
                assert!(harness.take_package_reply().is_none());

                let healthy = c_json(&json!({"alive": true}));
                assert_eq!(unsafe { ffi::publish_package_reply(healthy.as_ptr()) }, 1);
                assert_eq!(harness.take_package_reply(), Some(json!({"alive": true})));
            })
            .await;
        })
    }
}
