//! Four-section table and SplitMix64 reference-model verification for flat `EventBucket`,
//! prefix wire hook ordering, fail-closed `event_wire_codec_mask`, and `NonZeroU32` epoch tracking.

#[path = "../../../../tests/support/harness.rs"]
mod harness;

use cordis_core::Context;
use cordis_core::event::{
    Event, ListenerOptions, ListenerRegistration, OpaqueWirePayload, Routing, WireBytes,
    WireCodecId, WireCodecMask, observer_sync,
};
use harness::{SplitMix64, cordis_test};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::Arc;

// ============================================================================
// 1. Runner & Rig
// ============================================================================

struct BucketSeqEvent;
impl Event for BucketSeqEvent {
    const NAME: &'static str = "bucket/seq-probe";
    type Args = u32;
    type Output = u32;
}

#[derive(Clone, Copy)]
enum ScopePlacement {
    Root,
    ChildA,
    ChildB,
}

struct PrefixHookOrderCase {
    label: &'static str,
    registrations: &'static [(&'static str, ScopePlacement, bool, bool, bool, u8)],
    emit_target: &'static str,
    emit_scope: ScopePlacement,
    expected_first_emit: &'static [&'static str],
    expected_second_emit: &'static [&'static str],
}

fn codec_id(bit: u8) -> WireCodecId {
    WireCodecId::from_bit(bit).expect("single-bit wire codec")
}

fn wire_msg(bit: u8, tag: u8) -> OpaqueWirePayload {
    OpaqueWirePayload {
        codec: codec_id(bit),
        bytes: WireBytes::Shared(Arc::from([tag].as_slice())),
        origin_tag: None,
    }
}

fn assert_all_ok(suite: &str, failures: Vec<String>) {
    assert!(
        failures.is_empty(),
        "{suite} failed ({} case(s)):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

// ============================================================================
// 2. Positive & Single-Field Perturbation Table
// ============================================================================

const PREFIX_ORDER_CASES: &[PrefixHookOrderCase] = &[
    PrefixHookOrderCase {
        label: "append_vs_prepend_and_once_recomputes_order",
        registrations: &[
            (
                "first_append",
                ScopePlacement::Root,
                false,
                false,
                false,
                0b0011,
            ),
            (
                "second_prepend",
                ScopePlacement::Root,
                true,
                false,
                false,
                0b0011,
            ),
            (
                "third_prepend_once",
                ScopePlacement::Root,
                true,
                false,
                true,
                0b0001,
            ),
        ],
        emit_target: "ord/item",
        emit_scope: ScopePlacement::Root,
        expected_first_emit: &["third_prepend_once", "second_prepend", "first_append"],
        expected_second_emit: &["second_prepend", "first_append"],
    },
    PrefixHookOrderCase {
        label: "scoped_vs_global_prefix_visibility",
        registrations: &[
            (
                "root_ancestor",
                ScopePlacement::Root,
                false,
                false,
                false,
                0b0001,
            ),
            (
                "child_a_scoped",
                ScopePlacement::ChildA,
                false,
                false,
                false,
                0b0001,
            ),
            (
                "child_b_scoped",
                ScopePlacement::ChildB,
                false,
                false,
                false,
                0b0001,
            ),
            (
                "child_b_global",
                ScopePlacement::ChildB,
                false,
                true,
                false,
                0b0001,
            ),
        ],
        emit_target: "ord/scoped",
        emit_scope: ScopePlacement::ChildA,
        expected_first_emit: &["root_ancestor", "child_a_scoped", "child_b_global"],
        expected_second_emit: &["root_ancestor", "child_a_scoped", "child_b_global"],
    },
];

cordis_test! {
    async fn prefix_hook_ordering_and_scope_perturbation_table_holds() {
        let mut failures = Vec::new();

        for case in PREFIX_ORDER_CASES {
            let root = Context::new();
            let child_a = root.with_child_scope();
            let child_b = root.with_child_scope();
            let pick_ctx = |p: ScopePlacement| match p {
                ScopePlacement::Root => &root,
                ScopePlacement::ChildA => &child_a,
                ScopePlacement::ChildB => &child_b,
            };

            let trace: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
            let mut guards: Vec<ListenerRegistration> = Vec::new();

            for &(tag, place, prep, glob, once, mask_bits) in case.registrations {
                let mut opts = ListenerOptions::default();
                if prep {
                    opts = opts.prepend();
                }
                if glob {
                    opts = opts.global();
                }
                if once {
                    opts = opts.once();
                }
                let trace_cb = Arc::clone(&trace);
                let reg = pick_ctx(place)
                    .on_wire_prefix_with(
                        "ord/",
                        WireCodecMask::from_bits(mask_bits),
                        move |_ctx, _ev, _payload| {
                            let trace_cb = Arc::clone(&trace_cb);
                            async move {
                                trace_cb.lock().push(tag);
                                Ok::<_, Infallible>(None)
                            }
                        },
                        opts,
                    )
                    .expect("prefix registration succeeds");
                guards.push(reg);
            }

            let routing = Routing::Scoped(pick_ctx(case.emit_scope).scope());
            root.emit_wire(case.emit_target, routing.clone(), wire_msg(0b0001, 1))
                .await
                .expect("first emit_wire");
            let first = std::mem::take(&mut *trace.lock());
            if first != case.expected_first_emit {
                failures.push(format!(
                    "[{}] first emit got {:?}, expected {:?}",
                    case.label, first, case.expected_first_emit
                ));
            }

            root.emit_wire(case.emit_target, routing, wire_msg(0b0001, 2))
                .await
                .expect("second emit_wire");
            let second = std::mem::take(&mut *trace.lock());
            if second != case.expected_second_emit {
                failures.push(format!(
                    "[{}] second emit got {:?}, expected {:?}",
                    case.label, second, case.expected_second_emit
                ));
            }
            drop(guards);
        }

        assert_all_ok("PREFIX_ORDER_CASES", failures);
    }
}

// ============================================================================
// 3. Boundary & Fail-Closed Table
// ============================================================================

cordis_test! {
    async fn wire_codec_mask_fails_closed_to_empty_on_foreign_scope_and_closed_generation() {
        let local = Context::new();
        let other_runtime = Context::new();
        let _reg = local
            .on_wire_with(
                BucketSeqEvent::NAME,
                WireCodecMask::from_bits(0b0101),
                observer_sync(|_, _: OpaqueWirePayload| Ok::<_, Infallible>(())),
                ListenerOptions::default(),
            )
            .unwrap();

        let mut failures = Vec::new();
        if local.event_wire_codec_mask(BucketSeqEvent::NAME, &Routing::Unscoped)
            != WireCodecMask::from_bits(0b0101)
        {
            failures.push("local unscoped mask mismatch".to_owned());
        }
        let foreign_routing = Routing::Scoped(other_runtime.scope());
        if local.event_wire_codec_mask(BucketSeqEvent::NAME, &foreign_routing)
            != WireCodecMask::EMPTY
        {
            failures.push("event_wire_codec_mask did not fail closed on foreign Scope".to_owned());
        }
        if local.wire_codec_mask::<BucketSeqEvent>(&foreign_routing) != WireCodecMask::EMPTY {
            failures.push("wire_codec_mask did not fail closed on foreign Scope".to_owned());
        }

        #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
        {
            use cordis_core::{Plugin, PreparedPlugin, __internal::capture_foreign_context};

            struct CaptureCap(Arc<Mutex<Option<cordis_core::__internal::ForeignContextCapability>>>);
            impl Plugin for CaptureCap {
                type Config = ();
                type Input = ();
                type PrepareError = Infallible;
                type ApplyError = Infallible;
                fn prepare(&self, (): ()) -> Result<(), Infallible> {
                    Ok(())
                }
                async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
                    *self.0.lock() = Some(capture_foreign_context(&ctx).unwrap());
                    Ok(())
                }
            }

            let slot = Arc::new(Mutex::new(None));
            let fiber = local
                .spawn(PreparedPlugin::from_input(CaptureCap(Arc::clone(&slot)), ()))
                .await
                .unwrap();
            let cap = slot.lock().clone().expect("captured capability");
            if cap.logger().name().is_empty() {
                failures.push("live ForeignContextCapability logger name empty".to_owned());
            }
            let pref_reg = cap
                .enter()
                .unwrap()
                .on_wire_prefix_with(
                    "cap-pref/",
                    WireCodecMask::from_bits(0b0011),
                    |_, _, _| async { Ok::<_, Infallible>(None) },
                    ListenerOptions::default(),
                )
                .unwrap();
            assert!(pref_reg.remove());
            if cap.event_wire_codec_mask(BucketSeqEvent::NAME, &Routing::Unscoped)
                != WireCodecMask::from_bits(0b0101)
            {
                failures.push("live ForeignContextCapability mask mismatch".to_owned());
            }
            if cap.event_wire_codec_mask(BucketSeqEvent::NAME, &foreign_routing)
                != WireCodecMask::EMPTY
            {
                failures.push(
                    "ForeignContextCapability mask did not fail closed on foreign Scope".to_owned(),
                );
            }
            fiber.dispose().await.unwrap();
            drop(fiber);
            if cap.logger().name() != "foreign" {
                failures.push(format!(
                    "disposed ForeignContextCapability logger expected `foreign`, got `{}`",
                    cap.logger().name()
                ));
            }
            if cap.event_wire_codec_mask(BucketSeqEvent::NAME, &Routing::Unscoped)
                != WireCodecMask::EMPTY
            {
                failures.push(
                    "closed-generation ForeignContextCapability mask did not fail closed to EMPTY"
                        .to_owned(),
                );
            }
        }

        // Scoped local routing intersects only eligible hooks in `wire_codec_mask_by_str`.
        let child_a = local.with_child_scope();
        let child_b = local.with_child_scope();
        let _reg_b = child_b
            .on_wire_with(
                BucketSeqEvent::NAME,
                WireCodecMask::from_bits(0b0100),
                observer_sync(|_, _: OpaqueWirePayload| Ok::<_, Infallible>(())),
                ListenerOptions::default(),
            )
            .unwrap();
        if local.event_wire_codec_mask(BucketSeqEvent::NAME, &Routing::Scoped(child_a.scope()))
            != WireCodecMask::from_bits(0b0101)
        {
            failures.push("scoped wire_codec_mask_by_str leaked sibling scope mask".to_owned());
        }
        if local.event_wire_codec_mask(BucketSeqEvent::NAME, &Routing::Scoped(child_b.scope()))
            != WireCodecMask::from_bits(0b0100)
        {
            failures.push("scoped wire_codec_mask_by_str missed target child scope mask".to_owned());
        }

        assert_all_ok("ROUTING_MASK_FAIL_CLOSED", failures);
    }
}

// ============================================================================
// 4. SplitMix64 200-Step EventBucket & NonZeroU32 Epoch Reference-Model Probe
// ============================================================================

cordis_test! {
    async fn splitmix64_200_step_event_bucket_index_mask_and_epoch_model_holds() {
        let root = Context::new();
        let mut rng = SplitMix64::new(0xEB0C_4E70_2026_0034);

        // Reference model: ordered live entries (id, is_once, wire_mask: Option<u8>)
        struct ModelEntry {
            tag: u32,
            is_once: bool,
            wire_mask: Option<u8>,
            reg: Option<ListenerRegistration>,
        }

        let mut model: VecDeque<ModelEntry> = VecDeque::new();
        let delivered: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(Vec::new()));
        let mut next_tag = 1u32;

        // Scoped wire-mask query boundary checks: unregistered bucket, NativeOnly bucket,
        // and sibling-ineligible prefix hook.
        {
            let child_a = root.with_child_scope();
            let child_b = root.with_child_scope();
            assert_eq!(
                root.event_wire_codec_mask("unregistered/scoped", &Routing::Scoped(child_a.scope())),
                WireCodecMask::ALL
            );
            let native_only = root
                .on::<BucketSeqEvent, _>(observer_sync(|_, _: u32| Ok::<_, Infallible>(())))
                .unwrap();
            assert_eq!(
                root.event_wire_codec_mask(BucketSeqEvent::NAME, &Routing::Scoped(child_a.scope())),
                WireCodecMask::ALL
            );
            let sib_prefix = child_b
                .on_wire_prefix_with(
                    "scoped-pref/",
                    WireCodecMask::from_bits(0b0010),
                    |_, _, _| async { Ok::<_, Infallible>(None) },
                    ListenerOptions::default(),
                )
                .unwrap();
            assert_eq!(
                root.event_wire_codec_mask("scoped-pref/ev", &Routing::Scoped(child_a.scope())),
                WireCodecMask::ALL
            );
            assert!(sib_prefix.remove());
            assert!(native_only.remove());
        }

        #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
        let foreign_ev_owner = {
            struct ForeignNamedProbe;
            impl Event for ForeignNamedProbe {
                const NAME: &'static str = "bucket/foreign-named-template";
                const TRANSIENT_NAMED_CONTRACT: bool = true;
                type Args = u32;
                type Output = ();
            }
            let cap = cordis_core::__internal::capture_foreign_context(&root).unwrap();
            let local_child = root.with_child_scope();
            assert_eq!(
                cap.event_wire_codec_mask(BucketSeqEvent::NAME, &Routing::Scoped(local_child.scope())),
                WireCodecMask::ALL
            );
            let entered = cap.enter().unwrap();
            let noop_around = |_: Context,
                               v: u32,
                               next: cordis_core::event::Next<ForeignNamedProbe>| async move {
                let () = next.call(v).await?;
                Ok::<_, cordis_core::event::DispatchError>(())
            };
            let r1 = entered
                .on_dynamic_named::<ForeignNamedProbe, _, _, _, _, _, _>(
                    "dyn.ep".to_owned(),
                    |_, _: u32| async { Ok::<_, Infallible>(None) },
                    noop_around,
                    ListenerOptions::default(),
                )
                .unwrap();
            let id1 = r1.correlation_id();
            let (ep1, len1, cand0) = entered
                .named_emit_candidate::<ForeignNamedProbe>("dyn.ep".to_owned(), None, 0)
                .unwrap()
                .expect("first candidate exists");
            assert_eq!(len1, 1);
            assert_eq!(cand0, id1);
            assert!(
                entered
                    .named_listener_is_registered::<ForeignNamedProbe>("dyn.ep".to_owned(), &id1)
                    .unwrap()
            );

            let r2 = entered
                .on_dynamic_named::<ForeignNamedProbe, _, _, _, _, _, _>(
                    "dyn.ep".to_owned(),
                    |_, _: u32| async { Ok::<_, Infallible>(None) },
                    noop_around,
                    ListenerOptions::default(),
                )
                .unwrap();
            let id2 = r2.correlation_id();
            let (same_ep, len2, cand1) = entered
                .named_emit_candidate::<ForeignNamedProbe>("dyn.ep".to_owned(), Some(ep1), 1)
                .unwrap()
                .expect("second candidate exists in same live bucket epoch");
            assert_eq!(same_ep, ep1);
            assert_eq!(len2, 2);
            assert_eq!(cand1, id2);

            let order_seen = Arc::new(Mutex::new(Vec::new()));
            let r3_seen = Arc::clone(&order_seen);
            let r3_hold = Arc::new(());
            let r3_hold_cb = Arc::clone(&r3_hold);
            let r3 = entered
                .on_dynamic_named::<ForeignNamedProbe, _, _, _, _, _, _>(
                    "dyn.ep".to_owned(),
                    move |_, v: u32| {
                        let _keep = &r3_hold_cb;
                        let r3_seen = Arc::clone(&r3_seen);
                        async move {
                            r3_seen.lock().push(v);
                            Ok::<_, Infallible>(None)
                        }
                    },
                    noop_around,
                    ListenerOptions::default(),
                )
                .unwrap();
            let r3_hold_observer = Arc::clone(&r3_hold);
            let r_tail_check = entered
                .on_dynamic_named::<ForeignNamedProbe, _, _, _, _, _, _>(
                    "dyn.ep".to_owned(),
                    move |_, _: u32| {
                        assert_eq!(
                            Arc::strong_count(&r3_hold_observer),
                            3,
                            "final repeated occurrence must be taken from snapshot before trailing listener runs"
                        );
                        async { Ok::<_, Infallible>(None) }
                    },
                    noop_around,
                    ListenerOptions::default(),
                )
                .unwrap();
            let id_tail_check = r_tail_check.correlation_id();
            let r_stale = entered
                .on_dynamic_named::<ForeignNamedProbe, _, _, _, _, _, _>(
                    "dyn.ep".to_owned(),
                    |_, _: u32| async { Ok::<_, Infallible>(None) },
                    noop_around,
                    ListenerOptions::default(),
                )
                .unwrap();
            let stale_id = r_stale.correlation_id();
            assert!(r_stale.remove());
            assert!(
                !entered
                    .named_listener_is_registered::<ForeignNamedProbe>("dyn.ep".to_owned(), &stale_id)
                    .unwrap(),
                "non-empty bucket must report false for removed listener id"
            );
            let id3 = r3.correlation_id();
            entered
                .emit_named::<ForeignNamedProbe>(
                    "dyn.ep".to_owned(),
                    77,
                    Some(&[
                        stale_id,
                        id3.clone(),
                        id3.clone(),
                        id_tail_check,
                        id1.clone(),
                    ]),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(*order_seen.lock(), vec![77, 77]);
            assert!(r_tail_check.remove());
            assert!(r1.remove());
            assert!(r2.remove());
            assert!(r3.remove());
            assert!(
                !entered
                    .named_listener_is_registered::<ForeignNamedProbe>("dyn.ep".to_owned(), &id2)
                    .unwrap()
            );

            let r_reborn = entered
                .on_dynamic_named::<ForeignNamedProbe, _, _, _, _, _, _>(
                    "dyn.ep".to_owned(),
                    |_, _: u32| async { Ok::<_, Infallible>(None) },
                    noop_around,
                    ListenerOptions::default(),
                )
                .unwrap();
            assert_eq!(
                entered
                    .named_emit_candidate::<ForeignNamedProbe>("dyn.ep".to_owned(), Some(ep1), 0)
                    .unwrap(),
                None
            );
            let (ep_reborn, _, _) = entered
                .named_emit_candidate::<ForeignNamedProbe>("dyn.ep".to_owned(), None, 0)
                .unwrap()
                .expect("reborn bucket candidate");
            assert!(
                ep_reborn > ep1,
                "reborn bucket NonZeroU32 epoch must advance strictly"
            );

            // Exercise generation-gated wire registration & dispatch (`on_wire_*` / `*_wire`).
            use std::sync::atomic::{AtomicUsize, Ordering};
            let wire_hits = Arc::new(AtomicUsize::new(0));
            let wh_obs = Arc::clone(&wire_hits);
            let gw_obs = entered
                .on_wire_with(
                    "gen.wire.emit",
                    WireCodecMask::from_bits(0b0001),
                    observer_sync(move |_, _: OpaqueWirePayload| {
                        wh_obs.fetch_add(1, Ordering::SeqCst);
                        Ok::<_, Infallible>(())
                    }),
                    ListenerOptions::default(),
                )
                .unwrap();
            let sample_wire = OpaqueWirePayload {
                codec: codec_id(0b0001),
                bytes: WireBytes::Shared(Arc::from(9u32.to_le_bytes().as_slice())),
                origin_tag: Some(3),
            };
            entered
                .emit_wire("gen.wire.emit", Routing::Unscoped, sample_wire.clone())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(wire_hits.load(Ordering::SeqCst), 1);
            assert!(gw_obs.remove());

            let gw_pfx = entered
                .on_wire_prefix_with(
                    "gen.wire.q/",
                    WireCodecMask::from_bits(0b0001),
                    |_, _, p| async move { Ok::<_, Infallible>(Some(p)) },
                    ListenerOptions::default(),
                )
                .unwrap();
            let q_ans = entered
                .query_wire("gen.wire.q/hit", Routing::Unscoped, sample_wire.clone())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(q_ans, cordis_core::event::QueryOutcome::Answer(_)));
            assert!(gw_pfx.remove());

            let gw_map = entered
                .on_wire_with(
                    "gen.wire.wf",
                    WireCodecMask::from_bits(0b0001),
                    cordis_core::event::mapper_sync::<cordis_core::event::WireEvent, _>(
                        |_, p: OpaqueWirePayload| {
                            let v = u32::from_le_bytes(p.bytes.as_slice().try_into().unwrap());
                            Ok::<_, Infallible>(OpaqueWirePayload {
                                codec: p.codec,
                                bytes: WireBytes::Shared(Arc::from(
                                    (v + 5).to_le_bytes().as_slice(),
                                )),
                                origin_tag: p.origin_tag,
                            })
                        },
                    ),
                    ListenerOptions::default(),
                )
                .unwrap();
            let wf_ans = entered
                .waterfall_wire("gen.wire.wf", Routing::Unscoped, sample_wire, |p| async move {
                    Ok::<_, Infallible>(p)
                })
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                u32::from_le_bytes(wf_ans.bytes.as_slice().try_into().unwrap()),
                14
            );
            assert!(gw_map.remove());

            r_reborn
        };

        for step in 0..200u32 {
            let action = rng.next_range(4);
            match action {
                0 | 1 => {
                    let tag = next_tag;
                    next_tag += 1;
                    let prepend = rng.next_bool();
                    let is_once = rng.next_range(4) == 0;
                    let is_wire = rng.next_range(3) == 0;
                    let mut opts = ListenerOptions::default();
                    if prepend {
                        opts = opts.prepend();
                    }
                    if is_once {
                        opts = opts.once();
                    }

                    let (wire_mask, reg) = if is_wire {
                        let mask_bits = (1u8 << rng.next_range(4)) | 0b0001;
                        let del = Arc::clone(&delivered);
                        let r = root
                            .on_wire_with(
                                BucketSeqEvent::NAME,
                                WireCodecMask::from_bits(mask_bits),
                                observer_sync(move |_, _: OpaqueWirePayload| {
                                    del.lock().push(tag);
                                    Ok::<_, Infallible>(())
                                }),
                                opts,
                            )
                            .unwrap();
                        (Some(mask_bits), r)
                    } else {
                        let del = Arc::clone(&delivered);
                        let r = root
                            .on_with::<BucketSeqEvent, _>(
                                observer_sync(move |_, _: u32| {
                                    del.lock().push(tag);
                                    Ok::<_, Infallible>(())
                                }),
                                opts,
                            )
                            .unwrap();
                        (None, r)
                    };

                    let entry = ModelEntry {
                        tag,
                        is_once,
                        wire_mask,
                        reg: Some(reg),
                    };
                    if prepend {
                        model.push_front(entry);
                    } else {
                        model.push_back(entry);
                    }
                }
                2 if !model.is_empty() => {
                    let idx = rng.next_range(model.len());
                    let mut removed = model.remove(idx).expect("valid index");
                    let handle = removed.reg.take().expect("live registration");
                    assert!(handle.remove(), "step {step}: live removal must return true");
                }
                3 => {
                    delivered.lock().clear();
                    let has_wire = model.iter().any(|e| e.wire_mask.is_some());
                    if has_wire {
                        root.emit_with_wire_codec::<BucketSeqEvent, _, Infallible>(
                            Routing::Unscoped,
                            step,
                            |v| {
                                Ok(OpaqueWirePayload {
                                    codec: codec_id(0b0001),
                                    bytes: WireBytes::Shared(Arc::from(v.to_le_bytes().as_slice())),
                                    origin_tag: None,
                                })
                            },
                        )
                        .await
                        .unwrap();
                    } else {
                        root.emit::<BucketSeqEvent>(Routing::Unscoped, step)
                            .await
                            .unwrap();
                    }

                    let expected_tags: Vec<u32> = model.iter().map(|e| e.tag).collect();
                    let actual_tags = delivered.lock().clone();
                    assert_eq!(
                        actual_tags, expected_tags,
                        "step {step}: delivery order diverged from model"
                    );
                    model.retain(|e| !e.is_once);
                }
                _ => {}
            }

            let expected_mask = model
                .iter()
                .filter_map(|e| e.wire_mask)
                .fold(0xFFu8, |acc, m| acc & m);
            let actual_mask = root
                .event_wire_codec_mask(BucketSeqEvent::NAME, &Routing::Unscoped)
                .bits();
            assert_eq!(
                actual_mask, expected_mask,
                "step {step}: bucket_wire_codec_mask diverged"
            );
        }

        #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
        {
            assert!(foreign_ev_owner.remove());
        }
    }
}
