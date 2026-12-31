//! Section 2A of `bun_ffi_boundary_safety`: demultiplexed unsigned status/handle
//! round-trips for package/managed Loader, tagged `BunPortableNode`
//! (`Float64Bits`), `finish_portable_provider_call` active `QuotaExceeded` /
//! `InvalidArg` settlement, `BunEventRemoveStatus` 3-state transitions, and
//! `BunWaterfallTailOutcome::Next` receipt retention vs consumption.

use crate::{
    WorkerThreadRig, cordis_test, ffi, harness, nested_json_array, read_and_free_json,
    spawn_projected_instance,
};
use cordis_core::Context;
use cordis_js_exact_prototype::bun_ffi_boundary::{BunEventRemoveStatus, BunFfiTestHarness};
use cordis_loader::package_catalog::PreparedTargetCatalogBuilder;
use cordis_loader::{LoadPlanBuilder, PluginEntry};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::CString;
use std::sync::{Arc, OnceLock};
use tokio::sync::{Semaphore, SemaphorePermit, oneshot};

type WorkerPump = (
    std::thread::ThreadId,
    std::sync::mpsc::Sender<Box<dyn FnOnce() + Send>>,
);

static CALLBACK_GATE: OnceLock<Semaphore> = OnceLock::new();
static ACTIVE_WORKER_PUMP: OnceLock<Mutex<Option<WorkerPump>>> = OnceLock::new();
static PORTABLE_WAITERS: OnceLock<Mutex<HashMap<i32, oneshot::Sender<Option<Value>>>>> =
    OnceLock::new();
static MANAGED_WAITERS: OnceLock<Mutex<HashMap<i32, oneshot::Sender<i32>>>> = OnceLock::new();
static PROVIDER_QUEUE: OnceLock<Mutex<VecDeque<(u8, u32)>>> = OnceLock::new();

pub(crate) fn clear_active_worker_pump() {
    *active_worker_pump().lock() = None;
}

fn active_worker_pump() -> &'static Mutex<Option<WorkerPump>> {
    ACTIVE_WORKER_PUMP.get_or_init(|| Mutex::new(None))
}

pub(crate) struct CallbackSessionGuard<'a> {
    _permit: SemaphorePermit<'a>,
}

impl Drop for CallbackSessionGuard<'_> {
    fn drop(&mut self) {
        *active_worker_pump().lock() = None;
        portable_waiters().lock().clear();
        managed_waiters().lock().clear();
        provider_queue().lock().clear();
    }
}

pub(crate) async fn acquire_callback_session(
    worker: &WorkerThreadRig,
) -> CallbackSessionGuard<'static> {
    let sem = CALLBACK_GATE.get_or_init(|| Semaphore::new(1));
    let permit = sem.acquire().await.expect("callback gate open");
    portable_waiters().lock().clear();
    managed_waiters().lock().clear();
    provider_queue().lock().clear();
    *active_worker_pump().lock() = Some(worker.pump_handle());
    CallbackSessionGuard { _permit: permit }
}

fn portable_waiters() -> &'static Mutex<HashMap<i32, oneshot::Sender<Option<Value>>>> {
    PORTABLE_WAITERS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn managed_waiters() -> &'static Mutex<HashMap<i32, oneshot::Sender<i32>>> {
    MANAGED_WAITERS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn provider_queue() -> &'static Mutex<VecDeque<(u8, u32)>> {
    PROVIDER_QUEUE.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn take_and_deliver_portable(request: i32) {
    let raw = ffi::take_portable_reply(request);
    let payload = if raw.is_null() {
        None
    } else {
        let value = unsafe { read_and_free_json(raw) };
        if !ffi::take_portable_reply(request).is_null() {
            None
        } else {
            Some(value)
        }
    };
    if let Some(tx) = portable_waiters().lock().remove(&request) {
        let _ = tx.send(payload);
    }
}

pub(crate) extern "C" fn reentrant_portable_reply(request: i32) {
    // When invoked on the bound Worker thread, consume `take_portable_reply`
    // reentrantly inside the C callback to verify `publish_portable_reply`
    // drops `portable.lock()` first; when invoked from a Tokio worker thread,
    // schedule consumption onto the bound Worker thread like Bun's TSFN.
    let pump = active_worker_pump().lock().clone();
    match pump {
        Some((tid, _)) if std::thread::current().id() == tid => {
            take_and_deliver_portable(request);
        }
        Some((_, tx)) => {
            let _ = tx.send(Box::new(move || take_and_deliver_portable(request)));
        }
        None => {}
    }
}

extern "C" fn capture_managed_reply(request: i32, status: i32) {
    if let Some(tx) = managed_waiters().lock().remove(&request) {
        let _ = tx.send(status);
    }
}

pub(crate) extern "C" fn capture_provider_wake(op: u8, id: u32) {
    provider_queue().lock().push_back((op, id));
    if op == 1 {
        let pump = active_worker_pump().lock().clone();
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

pub(crate) async fn next_provider_wake() -> (u8, u32) {
    for _ in 0..500 {
        if let Some(item) = provider_queue().lock().pop_front() {
            return item;
        }
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    panic!("timed out waiting for providerWake dispatch");
}

pub(crate) struct PortableReplyWaiter(oneshot::Receiver<Option<Value>>);

impl PortableReplyWaiter {
    pub(crate) async fn recv(self) -> Value {
        self.0
            .await
            .expect("portable reply channel closed")
            .expect("expected non-null single-consume staged portable reply")
    }
}

pub(crate) fn register_portable_waiter(request: i32) -> PortableReplyWaiter {
    let (tx, rx) = oneshot::channel();
    portable_waiters().lock().insert(request, tx);
    PortableReplyWaiter(rx)
}

pub(crate) fn contract_descriptor(service: &str, interface: &str) -> Value {
    json!({
        "service": service,
        "namespace": "cordis.test",
        "package": "bun-ffi",
        "interface": interface,
        "version": "1.0.0",
        "schemaSha256": vec![0x42_u8; 32],
    })
}

fn event_descriptor(event: &str, interface: &str) -> Value {
    let packet_contract = json!({
        "namespace": "cordis.test",
        "package": "bun-ffi",
        "interface": interface,
        "version": "1.0.0",
        "schemaSha256": vec![0x24_u8; 32],
    });
    json!({
        "event": event,
        "args": packet_contract,
        "output": packet_contract,
    })
}

pub(crate) fn c_json(value: &Value) -> CString {
    CString::new(serde_json::to_vec(value).expect("serialize JSON")).expect("CString JSON")
}

cordis_test!(
    async fn package_reply_64_depth_boundary_and_managed_loader_update_roundtrip() {
        let root = Context::new();
        let harness = Arc::new(BunFfiTestHarness::new());
        let worker = WorkerThreadRig::spawn();
        let _session = acquire_callback_session(&worker).await;

        let rid = harness.runtime_id();
        assert_eq!(worker.run(move || ffi::register(rid)).await, 0);

        let harness_pkg = Arc::clone(&harness);
        worker
            .run(move || {
                let ok_64 = nested_json_array(64);
                let bad_65 = nested_json_array(65);
                assert_eq!(unsafe { ffi::publish_package_reply(ok_64.as_ptr()) }, 1);
                assert!(harness_pkg.take_package_reply().is_some());
                assert_eq!(unsafe { ffi::publish_package_reply(bad_65.as_ptr()) }, 0);
                assert!(harness_pkg.take_package_reply().is_none());
            })
            .await;

        let catalog = PreparedTargetCatalogBuilder::new().finish();
        let mut builder = LoadPlanBuilder::new();
        let mut decl = PluginEntry::new(Value::Null);
        decl.key = Some("unresolved-entry".into());
        let entry_id = builder.add_plugin(None, decl.clone()).expect("add plugin");
        let load = builder
            .finish()
            .expect("finish plan")
            .load_managed(&root, &catalog)
            .await;

        let mut ids = BTreeMap::new();
        ids.insert("occ-1".to_owned(), (entry_id, decl));
        harness.bind_managed_loader(load, catalog, ids);

        let (tx, rx) = oneshot::channel();
        managed_waiters().lock().insert(101, tx);

        worker
            .run(move || {
                assert_eq!(ffi::configure_managed_reply(Some(capture_managed_reply)), 1);
                let unknown = c_json(&json!(["occ-missing", {"k": 1}]));
                assert_eq!(unsafe { ffi::update_managed(100, unknown.as_ptr()) }, 0);

                let valid = c_json(&json!(["occ-1", {"k": 2}]));
                assert_eq!(unsafe { ffi::update_managed(101, valid.as_ptr()) }, 1);
            })
            .await;

        let status = rx.await.expect("managed reply delivered");
        assert_eq!(status, 0, "unresolved catalog key reports status 0 cleanly");

        worker.run(|| ffi::detach_managed_reply()).await;
        worker.shutdown();
    }
);

cordis_test!(
    async fn portable_service_tagged_float64_bits_and_provider_outcome_quota_settlement() {
        let root = Context::new();
        let harness = Arc::new(BunFfiTestHarness::new());
        let worker = WorkerThreadRig::spawn();
        let _session = acquire_callback_session(&worker).await;

        let rid = harness.runtime_id();
        assert_eq!(worker.run(move || ffi::register(rid)).await, 0);

        let (prov_fiber, prov_inst) =
            spawn_projected_instance(&root, harness.projections(), "bun/portable-svc-prov").await;
        let (cons_fiber, cons_inst) =
            spawn_projected_instance(&root, harness.projections(), "bun/portable-svc-cons").await;

        let reference_id = worker
            .run(move || {
                ffi::configure_portable_reply(Some(reentrant_portable_reply));
                ffi::configure_portable_provider(Some(capture_provider_wake));

                let desc = c_json(&contract_descriptor("bun.math", "MathV1"));
                let pub_res = unsafe {
                    read_and_free_json(ffi::provide_portable(prov_inst, 7, desc.as_ptr()))
                };
                assert_eq!(pub_res["status"], "ok");

                let dup_res = unsafe {
                    read_and_free_json(ffi::provide_portable(prov_inst, 8, desc.as_ptr()))
                };
                assert_eq!(dup_res["status"], "error");

                let res =
                    unsafe { read_and_free_json(ffi::resolve_portable(cons_inst, desc.as_ptr())) };
                assert_eq!(res["status"], "ok");
                res["reference"].as_u64().expect("reference u32") as u32
            })
            .await;

        let neg_zero_bits = (-0.0_f64).to_bits();
        let nan_bits = f64::NAN.to_bits();
        let inf_bits = f64::INFINITY.to_bits();
        let req_packet = json!({
            "root": 0,
            "nodes": [
                {"kind": "sequence", "value": [1, 2, 3, 4, 5, 6, 7, 8]},
                {"kind": "float64Bits", "value": [(neg_zero_bits >> 32) as u32, neg_zero_bits as u32]},
                {"kind": "float64Bits", "value": [(nan_bits >> 32) as u32, nan_bits as u32]},
                {"kind": "float64Bits", "value": [(inf_bits >> 32) as u32, inf_bits as u32]},
                {"kind": "signed", "value": "-9223372036854775808"},
                {"kind": "unsigned", "value": "18446744073709551615"},
                {"kind": "bytes", "value": [1, 2, 255]},
                {"kind": "variant", "value": ["some", 8]},
                {"kind": "text", "value": "echo-ok"},
            ]
        });

        let rx_ok = register_portable_waiter(201);
        let send_pkt = req_packet.clone();
        worker
            .run(move || {
                let raw = c_json(&send_pkt);
                assert_eq!(
                    unsafe { ffi::invoke_portable(201, reference_id, raw.as_ptr()) },
                    1
                );
            })
            .await;

        let (wake_op, call_id) = next_provider_wake().await;
        assert_eq!(wake_op, 0);
        worker
            .run(move || {
                let taken =
                    unsafe { read_and_free_json(ffi::take_portable_provider_call(call_id as i32)) };
                assert!(ffi::take_portable_provider_call(call_id as i32).is_null());
                assert_eq!(taken[0], 7);
                let echoed = json!({ "status": "ok", "packet": taken[1] });
                let echoed_c = c_json(&echoed);
                unsafe { ffi::finish_portable_provider_call(call_id as i32, echoed_c.as_ptr()) };
            })
            .await;

        let reply_ok = rx_ok.recv().await;
        assert_eq!(reply_ok["status"], "ok");
        assert_eq!(
            reply_ok["packet"]["nodes"][1]["value"],
            json!([(neg_zero_bits >> 32) as u32, neg_zero_bits as u32])
        );
        assert_eq!(
            reply_ok["packet"]["nodes"][3]["value"],
            json!([(inf_bits >> 32) as u32, inf_bits as u32])
        );

        let rx_quota = register_portable_waiter(202);
        let unit_pkt = json!({"root": 0, "nodes": [{"kind": "unit"}]});
        let unit_pkt_clone = unit_pkt.clone();
        worker
            .run(move || {
                let raw = c_json(&unit_pkt_clone);
                assert_eq!(
                    unsafe { ffi::invoke_portable(202, reference_id, raw.as_ptr()) },
                    1
                );
            })
            .await;
        let (_, quota_call_id) = next_provider_wake().await;
        worker
            .run(move || {
                let _ = unsafe {
                    read_and_free_json(ffi::take_portable_provider_call(quota_call_id as i32))
                };
                let deep = nested_json_array(65);
                unsafe {
                    ffi::finish_portable_provider_call(quota_call_id as i32, deep.as_ptr());
                }
            })
            .await;
        let reply_quota = rx_quota.recv().await;
        assert_eq!(reply_quota["status"], "error");
        assert_eq!(
            reply_quota["error"]["code"],
            "portable/js-provider-quota-exceeded"
        );

        let rx_null = register_portable_waiter(203);
        worker
            .run(move || {
                let raw = c_json(&unit_pkt);
                assert_eq!(
                    unsafe { ffi::invoke_portable(203, reference_id, raw.as_ptr()) },
                    1
                );
            })
            .await;
        let (_, null_call_id) = next_provider_wake().await;
        worker
            .run(move || {
                let _ = unsafe {
                    read_and_free_json(ffi::take_portable_provider_call(null_call_id as i32))
                };
                unsafe {
                    ffi::finish_portable_provider_call(null_call_id as i32, std::ptr::null());
                }
            })
            .await;
        let reply_null = rx_null.recv().await;
        assert_eq!(reply_null["status"], "error");
        assert_eq!(
            reply_null["error"]["code"],
            "portable/js-provider-invalid-outcome"
        );

        cons_fiber.dispose().await.unwrap();
        prov_fiber.dispose().await.unwrap();
        worker.run(|| ffi::detach_portable_reply()).await;
        worker.shutdown();
    }
);

cordis_test!(
    async fn event_remove_three_state_status_and_waterfall_next_receipt_retention() {
        let root = Context::new();
        let harness = Arc::new(BunFfiTestHarness::new());
        let worker = WorkerThreadRig::spawn();
        let _session = acquire_callback_session(&worker).await;

        let rid = harness.runtime_id();
        assert_eq!(worker.run(move || ffi::register(rid)).await, 0);

        let (fiber_a, inst_a) =
            spawn_projected_instance(&root, harness.projections(), "bun/event-inst-a").await;
        let (fiber_b, inst_b) =
            spawn_projected_instance(&root, harness.projections(), "bun/event-inst-b").await;

        worker
            .run(move || {
                ffi::configure_portable_reply(Some(reentrant_portable_reply));
                ffi::configure_portable_provider(Some(capture_provider_wake));

                let ev = c_json(&event_descriptor("bun.ev.remove", "EvRemoveV1"));
                let reg = unsafe {
                    read_and_free_json(ffi::register_portable_event(inst_a, 11, 0, ev.as_ptr()))
                };
                assert_eq!(reg["status"], "ok");
                assert_eq!(reg["registration"], 11);

                assert_eq!(
                    ffi::remove_portable_event(inst_b, 11),
                    BunEventRemoveStatus::StaleRegistration as u8
                );
                assert_eq!(
                    ffi::remove_portable_event(inst_a, 11),
                    BunEventRemoveStatus::Removed as u8
                );
                assert_eq!(
                    ffi::remove_portable_event(inst_a, 11),
                    BunEventRemoveStatus::AlreadyRemoved as u8
                );
                assert_eq!(
                    ffi::remove_portable_event(inst_a, 999),
                    BunEventRemoveStatus::StaleRegistration as u8
                );
            })
            .await;

        worker
            .run(move || {
                let ev = c_json(&event_descriptor("bun.ev.fail", "EvFailV1"));
                let reg = unsafe {
                    read_and_free_json(ffi::register_portable_event(inst_a, 21, 0, ev.as_ptr()))
                };
                assert_eq!(reg["status"], "ok");
            })
            .await;

        let rx_q = register_portable_waiter(301);
        worker
            .run(move || {
                let payload = c_json(&json!([
                    event_descriptor("bun.ev.fail", "EvFailV1"),
                    {"root": 0, "nodes": [{"kind": "text", "value": "q"}]}
                ]));
                assert_eq!(
                    unsafe { ffi::query_portable_event(301, inst_b, payload.as_ptr()) },
                    1
                );
            })
            .await;
        let (_, q_call_id) = next_provider_wake().await;
        worker
            .run(move || {
                let _ = unsafe {
                    read_and_free_json(ffi::take_portable_provider_call(q_call_id as i32))
                };
                let err_out = c_json(&json!({
                    "status": "error",
                    "code": "domain/query-boom",
                    "message": "query listener rejected"
                }));
                unsafe { ffi::finish_portable_provider_call(q_call_id as i32, err_out.as_ptr()) };
            })
            .await;
        let q_reply = rx_q.recv().await;
        assert_eq!(q_reply["status"], "error");
        let receipt = q_reply["error"]["receipt"].as_u64().expect("receipt") as u32;
        assert_eq!(receipt, 301);

        worker
            .run(move || {
                assert_eq!(ffi::consume_event_failure_receipt(inst_a, receipt), 0);
                assert_eq!(ffi::consume_event_failure_receipt(inst_b, receipt), 1);
                assert_eq!(ffi::consume_event_failure_receipt(inst_b, receipt), 0);
            })
            .await;

        worker
            .run(move || {
                let wf_ev = c_json(&event_descriptor("bun.ev.wf", "EvWfV1"));
                let outer = unsafe {
                    read_and_free_json(ffi::register_portable_event(inst_a, 31, 3, wf_ev.as_ptr()))
                };
                assert_eq!(outer["status"], "ok");
                let inner = unsafe {
                    read_and_free_json(ffi::register_portable_event(inst_a, 32, 3, wf_ev.as_ptr()))
                };
                assert_eq!(inner["status"], "ok");
            })
            .await;

        let rx_wf_start = register_portable_waiter(401);
        worker
            .run(move || {
                let start = c_json(&json!([
                    event_descriptor("bun.ev.wf", "EvWfV1"),
                    {"root": 0, "nodes": [{"kind": "text", "value": "seed"}]}
                ]));
                assert_eq!(
                    unsafe { ffi::start_portable_waterfall(401, inst_b, start.as_ptr()) },
                    1
                );
            })
            .await;

        let (_, outer_call) = next_provider_wake().await;
        let rx_outer_next = register_portable_waiter(402);
        worker
            .run(move || {
                let taken = unsafe {
                    read_and_free_json(ffi::take_portable_provider_call(outer_call as i32))
                };
                assert_eq!(taken[0], 31);
                assert_eq!(taken[2], true);
                let pkt = c_json(&taken[1]);
                assert_eq!(
                    unsafe { ffi::call_portable_next(402, outer_call as i32, pkt.as_ptr()) },
                    1
                );
            })
            .await;

        let (_, inner_call) = next_provider_wake().await;
        worker
            .run(move || {
                let taken = unsafe {
                    read_and_free_json(ffi::take_portable_provider_call(inner_call as i32))
                };
                assert_eq!(taken[0], 32);
                let fail = c_json(&json!({
                    "status": "error",
                    "code": "domain/inner-around",
                    "message": "inner around failed"
                }));
                unsafe { ffi::finish_portable_provider_call(inner_call as i32, fail.as_ptr()) };
            })
            .await;

        let next_reply = rx_outer_next.recv().await;
        assert_eq!(next_reply["status"], "error");
        assert_eq!(next_reply["error"]["kind"], "listenerDomain");
        let next_receipt = next_reply["receipt"].as_u64().expect("next receipt u32") as u32;
        assert_eq!(next_receipt, 402);

        let rx_tail = register_portable_waiter(403);
        worker
            .run(move || {
                let start2 = c_json(&json!([
                    event_descriptor("bun.ev.tail", "EvTailV1"),
                    {"root": 0, "nodes": [{"kind": "text", "value": "tail-seed"}]}
                ]));
                assert_eq!(
                    unsafe { ffi::start_portable_waterfall(403, inst_b, start2.as_ptr()) },
                    1
                );
            })
            .await;
        let tail_reply = rx_tail.recv().await;
        assert_eq!(tail_reply["status"], "tail");
        assert_eq!(tail_reply["suspension"], 403);

        let harness_wf = Arc::clone(&harness);
        worker
            .run(move || {
                let forged = c_json(&json!({"status": "next", "receipt": 999_999_u32}));
                assert_eq!(
                    unsafe { ffi::resume_portable_waterfall(404, 403, forged.as_ptr()) },
                    0
                );
                assert_eq!(
                    harness_wf.portable_counts().waterfalls,
                    1,
                    "forged receipt must retain waterfall suspension"
                );
            })
            .await;

        let rx_resumed = register_portable_waiter(405);
        worker
            .run(move || {
                let valid_next = c_json(&json!({"status": "next", "receipt": next_receipt}));
                assert_eq!(
                    unsafe { ffi::resume_portable_waterfall(405, 403, valid_next.as_ptr()) },
                    1
                );
            })
            .await;
        let resumed_reply = rx_resumed.recv().await;
        assert_eq!(resumed_reply["status"], "error");
        assert_eq!(resumed_reply["error"]["kind"], "listenerDomain");
        assert_eq!(resumed_reply["error"]["code"], "domain/inner-around");

        let rx_dup_resume = register_portable_waiter(406);
        worker
            .run(move || {
                let ok_tail = c_json(&json!({
                    "status": "ok",
                    "packet": {"root": 0, "nodes": [{"kind": "unit"}]}
                }));
                assert_eq!(
                    unsafe { ffi::resume_portable_waterfall(406, 403, ok_tail.as_ptr()) },
                    1
                );
            })
            .await;
        let dup_reply = rx_dup_resume.recv().await;
        assert_eq!(dup_reply["error"]["code"], "portable/already-used");

        worker
            .run(move || {
                let finish_outer = c_json(&json!({
                    "status": "ok",
                    "packet": {"root": 0, "nodes": [{"kind": "text", "value": "recovered"}]}
                }));
                unsafe {
                    ffi::finish_portable_provider_call(outer_call as i32, finish_outer.as_ptr());
                }
            })
            .await;
        let wf1_done = rx_wf_start.recv().await;
        assert_eq!(wf1_done["status"], "complete");

        fiber_b.dispose().await.unwrap();
        fiber_a.dispose().await.unwrap();
        worker.run(|| ffi::detach_portable_reply()).await;
        worker.shutdown();
    }
);
