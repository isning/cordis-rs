//! Section 2B of `bun_ffi_boundary_safety`: portable capability lifecycle,
//! split `close_capability_stream` vs `close_capability_receiver`,
//! `PortableCapabilityUnitProjection` sentinel-free unit replies,
//! `claims::invoke_with_claims` transfer & exhaustion zero-burn, and `O(k)`
//! per-instance `retire_portable_references` sibling isolation.

use crate::portable_roundtrips::{
    acquire_callback_session, c_json, capture_provider_wake, contract_descriptor,
    next_provider_wake, provider_queue, reentrant_portable_reply, register_portable_waiter,
};
use crate::{
    WorkerThreadRig, cordis_test, ffi, harness, read_and_free_json, spawn_projected_instance,
};
use cordis_core::Context;
use cordis_js_exact_prototype::bun_ffi_boundary::BunFfiTestHarness;
use serde_json::json;
use std::sync::Arc;

cordis_test!(
    async fn capability_streams_unit_projections_claims_transfer_zero_burn_and_sibling_retire() {
        let root = Context::new();
        let harness = Arc::new(BunFfiTestHarness::new());
        let worker = WorkerThreadRig::spawn();
        let _session = acquire_callback_session(&worker).await;

        let rid = harness.runtime_id();
        assert_eq!(worker.run(move || ffi::register(rid)).await, 0);

        let (fiber_a, inst_a) =
            spawn_projected_instance(&root, harness.projections(), "bun/cap-inst-a").await;
        let (fiber_b, inst_b) =
            spawn_projected_instance(&root, harness.projections(), "bun/cap-inst-b").await;

        let harness_cap = Arc::clone(&harness);
        let (moved_owner, borrowed_ref, s1_tx, s1_rx, s2_rx) = worker
            .run(move || {
                ffi::configure_portable_reply(Some(reentrant_portable_reply));
                ffi::configure_portable_provider(Some(capture_provider_wake));

                let cap_desc = c_json(&contract_descriptor(
                    "cordis.portable.capability",
                    "CapAlphaV1",
                ));
                let issued = unsafe {
                    read_and_free_json(ffi::issue_capability(inst_a, 51, cap_desc.as_ptr()))
                };
                assert_eq!(issued["status"], "ok");
                let owner_h = issued["handle"].as_u64().unwrap() as u32;
                assert!(owner_h > 0);

                // Contract-mismatch `move_capability` burns ZERO monotonic handles and preserves `owner_h`.
                let cursor_before_bad_move = harness_cap.handle_cursor();
                let bad_move_arg = c_json(&json!([
                    contract_descriptor("cordis.portable.capability", "CapWrongV1"),
                    {"root": 0, "nodes": [{"kind": "unit"}]}
                ]));
                let bad_move = unsafe {
                    read_and_free_json(ffi::move_capability(inst_a, owner_h, bad_move_arg.as_ptr()))
                };
                assert_eq!(bad_move["status"], "error");
                assert_eq!(bad_move["error"]["kind"], "contractMismatch");
                assert_eq!(harness_cap.handle_cursor(), cursor_before_bad_move);

                // Valid `move_capability` allocates exact next `NonZeroU32`.
                let ok_move_arg = c_json(&json!([
                    contract_descriptor("cordis.portable.capability", "CapAlphaV1"),
                    {"root": 0, "nodes": [{"kind": "unit"}]}
                ]));
                let moved = unsafe {
                    read_and_free_json(ffi::move_capability(inst_a, owner_h, ok_move_arg.as_ptr()))
                };
                assert_eq!(moved["status"], "ok");
                let moved_h = moved["handle"].as_u64().unwrap() as u32;
                assert_ne!(moved_h, owner_h);

                let borrowed =
                    unsafe { read_and_free_json(ffi::borrow_capability(inst_a, moved_h)) };
                assert_eq!(borrowed["status"], "ok");
                let ref_h = borrowed["handle"].as_u64().unwrap() as u32;

                // Open two valid streams: stream 1 for paired close, stream 2 for receiver-only close.
                let s1 = unsafe { read_and_free_json(ffi::open_capability_stream(ref_h, 1)) };
                assert_eq!(s1["status"], "ok");
                let s1_tx = s1["sender"].as_u64().unwrap() as u32;
                let s1_rx = s1["receiver"].as_u64().unwrap() as u32;

                let s2 = unsafe { read_and_free_json(ffi::open_capability_stream(ref_h, 1)) };
                assert_eq!(s2["status"], "ok");
                let s2_rx = s2["receiver"].as_u64().unwrap() as u32;

                // `grant_capability_stream` returns `PortableCapabilityUnitProjection` (`{"status":"ok"}`).
                let granted = unsafe { read_and_free_json(ffi::grant_capability_stream(s1_rx, 2)) };
                assert_eq!(granted, json!({"status": "ok"}));

                (moved_h, ref_h, s1_tx, s1_rx, s2_rx)
            })
            .await;

        let rx_send = register_portable_waiter(501);
        let rx_recv = register_portable_waiter(502);
        worker
            .run(move || {
                let item =
                    c_json(&json!({"root": 0, "nodes": [{"kind": "text", "value": "chunk-1"}]}));
                assert_eq!(
                    unsafe { ffi::send_capability_stream(501, s1_tx, item.as_ptr()) },
                    1
                );
                assert_eq!(ffi::receive_capability_stream(502, s1_rx), 1);
            })
            .await;
        assert_eq!(rx_send.recv().await, json!({"status": "ok"}));
        let received = rx_recv.recv().await;
        assert_eq!(received["status"], "item");
        assert_eq!(received["packet"]["nodes"][0]["value"], "chunk-1");

        let rx_close_pair = register_portable_waiter(503);
        let rx_close_recv = register_portable_waiter(504);
        worker
            .run(move || {
                assert_eq!(ffi::close_capability_stream(503, s1_tx, s1_rx), 1);
                assert_eq!(ffi::close_capability_receiver(504, s2_rx), 1);
            })
            .await;
        assert_eq!(rx_close_pair.recv().await, json!({"status": "ok"}));
        assert_eq!(rx_close_recv.recv().await, json!({"status": "ok"}));

        let rx_cap_inv = register_portable_waiter(505);
        worker
            .run(move || {
                let pkt = c_json(&json!({"root": 0, "nodes": [{"kind": "unit"}]}));
                assert_eq!(
                    unsafe { ffi::invoke_capability(505, borrowed_ref, pkt.as_ptr()) },
                    1
                );
            })
            .await;
        let (_, cap_call_id) = next_provider_wake().await;
        worker
            .run(move || {
                let _ = unsafe {
                    read_and_free_json(ffi::take_portable_provider_call(cap_call_id as i32))
                };
                let ok_out = c_json(&json!({
                    "status": "ok",
                    "packet": {"root": 0, "nodes": [{"kind": "boolean", "value": true}]}
                }));
                unsafe { ffi::finish_portable_provider_call(cap_call_id as i32, ok_out.as_ptr()) };
            })
            .await;
        assert_eq!(rx_cap_inv.recv().await["status"], "ok");

        let rx_release = register_portable_waiter(506);
        worker
            .run(move || {
                assert_eq!(ffi::release_capability(506, moved_owner), 1);
            })
            .await;
        assert_eq!(rx_release.recv().await, json!({"status": "ok"}));

        // Opening a stream on a closed capability occurrence fails closed and burns ZERO handles.
        let harness_closed_stream = Arc::clone(&harness);
        worker
            .run(move || {
                let cursor_before_closed = harness_closed_stream.handle_cursor();
                let closed_stream =
                    unsafe { read_and_free_json(ffi::open_capability_stream(borrowed_ref, 4)) };
                assert_eq!(closed_stream["status"], "error");
                assert_eq!(harness_closed_stream.handle_cursor(), cursor_before_closed);
                ffi::drop_capability_ref(borrowed_ref);
            })
            .await;
        assert!(
            provider_queue().lock().contains(&(1, 51)),
            "releasing capability must emit unsigned retirement wake `(1, 51)`"
        );

        let (svc_ref_on_a, cap_to_transfer) = worker
            .run(move || {
                let svc_desc = c_json(&contract_descriptor("bun.vault", "VaultV1"));
                let pub_b = unsafe {
                    read_and_free_json(ffi::provide_portable(inst_b, 61, svc_desc.as_ptr()))
                };
                assert_eq!(pub_b["status"], "ok");
                let resolved_a =
                    unsafe { read_and_free_json(ffi::resolve_portable(inst_a, svc_desc.as_ptr())) };
                let svc_ref = resolved_a["reference"].as_u64().unwrap() as u32;

                let cap_desc = c_json(&contract_descriptor(
                    "cordis.portable.capability",
                    "VaultKeyV1",
                ));
                let cap_a = unsafe {
                    read_and_free_json(ffi::issue_capability(inst_a, 62, cap_desc.as_ptr()))
                };
                let cap_h = cap_a["handle"].as_u64().unwrap() as u32;
                (svc_ref, cap_h)
            })
            .await;

        provider_queue().lock().clear();
        let rx_claims = register_portable_waiter(601);
        worker
            .run(move || {
                let call_arg = c_json(&json!([
                    {"root": 0, "nodes": [{"kind": "unit"}]},
                    {"owners": [cap_to_transfer], "borrows": [], "senders": [], "receivers": []}
                ]));
                assert_eq!(
                    unsafe { ffi::invoke_with_claims(601, svc_ref_on_a, call_arg.as_ptr()) },
                    1
                );
            })
            .await;
        let (_, claims_call_id) = next_provider_wake().await;
        let transferred_handle_on_b = worker
            .run(move || {
                let taken = unsafe {
                    read_and_free_json(ffi::take_portable_provider_call(claims_call_id as i32))
                };
                let guest_owner = taken[4]["owners"][0]["handle"].as_u64().unwrap() as u32;
                let ok_out = c_json(&json!({
                    "status": "ok",
                    "packet": {"root": 0, "nodes": [{"kind": "unit"}]}
                }));
                unsafe {
                    ffi::finish_portable_provider_call(claims_call_id as i32, ok_out.as_ptr());
                }
                guest_owner
            })
            .await;
        assert_eq!(rx_claims.recv().await["status"], "ok");

        let harness_exh = Arc::clone(&harness);
        worker
            .run(move || {
                let saved = harness_exh.handle_cursor();
                harness_exh.set_handle_cursor(u32::MAX);
                let cap_desc = c_json(&contract_descriptor(
                    "cordis.portable.capability",
                    "ExhaustedV1",
                ));
                assert!(unsafe { ffi::issue_capability(inst_b, 77, cap_desc.as_ptr()) }.is_null());
                assert!(ffi::borrow_capability(inst_b, transferred_handle_on_b).is_null());
                assert_eq!(harness_exh.handle_cursor(), u32::MAX);
                harness_exh.set_handle_cursor(saved);

                ffi::retire_portable_references(inst_a);
            })
            .await;
        assert_eq!(harness.portable_counts().references, 0);
        assert_eq!(harness.portable_counts().capability_owners, 1);

        let rx_rel_b = register_portable_waiter(602);
        worker
            .run(move || {
                assert_eq!(ffi::release_capability(602, transferred_handle_on_b), 1);
                ffi::retire_portable_references(inst_b);
            })
            .await;
        assert_eq!(rx_rel_b.recv().await, json!({"status": "ok"}));
        assert!(
            harness.portable_counts().is_zero(),
            "expected all 9 portable tables + by_instance to reach zero: {:?}",
            harness.portable_counts()
        );

        fiber_b.dispose().await.unwrap();
        fiber_a.dispose().await.unwrap();
        worker.run(|| ffi::detach_portable_reply()).await;
        worker.shutdown();
    }
);
