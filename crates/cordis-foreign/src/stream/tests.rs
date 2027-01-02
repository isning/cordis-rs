use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll, Waker};

use cordis_core::__internal::PortableCapabilityError;
use cordis_core::{Context as CoreContext, Plugin, PreparedPlugin};
use parking_lot::Mutex;

use super::{
    BoundedCreditQueue, CordisStreamError, CordisStreamHub, CordisStreamLimits, CoreStreamAnchor,
    HostStreamRegistry, MAX_STREAM_CREDIT_USIZE,
};
#[cfg(not(miri))]
use crate::test_harness::{self as harness, cordis_test};
use crate::{ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, PluginExecutor};
use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::v1::{MAX_STREAM_CREDIT, WireCodec};
use std::sync::atomic::{AtomicUsize, Ordering};

// =========================================================================
// 1. Runner & Rig
// =========================================================================

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

struct RefCreditModel {
    credits: usize,
    queue: VecDeque<u64>,
    sender_finished: bool,
    closed: bool,
}

impl RefCreditModel {
    fn new(initial: usize) -> Self {
        Self {
            credits: initial,
            queue: VecDeque::new(),
            sender_finished: false,
            closed: false,
        }
    }

    fn try_send(&mut self, item: u64) -> Result<bool, ()> {
        if self.closed || self.sender_finished {
            return Err(());
        }
        if self.credits == 0 {
            return Ok(false);
        }
        self.credits -= 1;
        self.queue.push_back(item);
        Ok(true)
    }

    fn try_recv(&mut self) -> Option<Option<u64>> {
        if let Some(v) = self.queue.pop_front() {
            return Some(Some(v));
        }
        if self.closed || self.sender_finished {
            Some(None)
        } else {
            None
        }
    }

    fn grant(&mut self, delta: usize) -> Result<(), bool> {
        if delta == 0 {
            return Err(false);
        }
        if self.closed {
            return Err(true);
        }
        let Some(next) = self.credits.checked_add(delta) else {
            return Err(false);
        };
        if next > MAX_STREAM_CREDIT_USIZE {
            return Err(false);
        }
        self.credits = next;
        Ok(())
    }
}

struct CaptureExec(Arc<Mutex<Option<ForeignContext>>>);
struct CaptureInst(Arc<Mutex<Option<ForeignContext>>>);

impl ForeignInstance for CaptureInst {
    type Error = std::convert::Infallible;

    fn activate(&mut self, context: ForeignContext) -> ExecutorFuture<'_, Result<(), Self::Error>> {
        let slot = Arc::clone(&self.0);
        Box::pin(async move {
            context
                .bind_portable_execution_domain(
                    cordis_core::__internal::PortableExecutionDomain::reentrant(),
                )
                .unwrap();
            *slot.lock() = Some(context);
            Ok(())
        })
    }

    fn close(self) -> ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async { Ok(()) })
    }
}

impl PluginExecutor for CaptureExec {
    type Config = ();
    type Definition = ();
    type Instance = CaptureInst;
    type Error = std::convert::Infallible;

    fn prepare(&self, _config: ()) -> Result<(), Self::Error> {
        Ok(())
    }

    fn instantiate(&self, _definition: ()) -> ExecutorFuture<'_, Result<CaptureInst, Self::Error>> {
        let slot = Arc::clone(&self.0);
        Box::pin(async move { Ok(CaptureInst(slot)) })
    }
}

async fn spawn_fctx(
    root: &CoreContext,
    name: &'static str,
) -> (cordis_core::FiberHandle, ForeignContext) {
    let slot = Arc::new(Mutex::new(None));
    let plugin = ForeignPlugin::new(name, Arc::new(CaptureExec(Arc::clone(&slot))));
    let input = plugin.prepare(()).unwrap();
    let handle = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let fctx = slot.lock().take().unwrap();
    (handle, fctx)
}

// =========================================================================
// 2. Named CreditStepCase Table
// =========================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExpectedCreditErr {
    Ok,
    Codec,
    CreditOverflow,
    Closed,
}

struct CreditStepCase {
    name: &'static str,
    initial: usize,
    grant: Option<usize>,
    close_before_grant: bool,
    expected: ExpectedCreditErr,
}

fn classify_err<T>(res: Result<T, CordisStreamError>) -> ExpectedCreditErr {
    match res {
        Ok(_) => ExpectedCreditErr::Ok,
        Err(CordisStreamError::Codec(_)) => ExpectedCreditErr::Codec,
        Err(CordisStreamError::Capability(PortableCapabilityError::CreditOverflow)) => {
            ExpectedCreditErr::CreditOverflow
        }
        Err(CordisStreamError::Closed) => ExpectedCreditErr::Closed,
        Err(other) => panic!("unexpected stream credit error: {other:?}"),
    }
}

#[test]
fn credit_step_case_table_enforces_fail_closed_max_stream_credit() {
    let cases = [
        CreditStepCase {
            name: "initial_exact_max_succeeds",
            initial: MAX_STREAM_CREDIT_USIZE,
            grant: None,
            close_before_grant: false,
            expected: ExpectedCreditErr::Ok,
        },
        CreditStepCase {
            name: "initial_above_max_fails_closed",
            initial: MAX_STREAM_CREDIT_USIZE + 1,
            grant: None,
            close_before_grant: false,
            expected: ExpectedCreditErr::CreditOverflow,
        },
        CreditStepCase {
            name: "grant_zero_rejected",
            initial: 4,
            grant: Some(0),
            close_before_grant: false,
            expected: ExpectedCreditErr::Codec,
        },
        CreditStepCase {
            name: "grant_up_to_exact_max_succeeds",
            initial: 16,
            grant: Some(MAX_STREAM_CREDIT_USIZE - 16),
            close_before_grant: false,
            expected: ExpectedCreditErr::Ok,
        },
        CreditStepCase {
            name: "grant_one_over_max_fails_closed",
            initial: 16,
            grant: Some(MAX_STREAM_CREDIT_USIZE - 15),
            close_before_grant: false,
            expected: ExpectedCreditErr::CreditOverflow,
        },
        CreditStepCase {
            name: "grant_usize_max_overflow_fails_closed",
            initial: 1,
            grant: Some(usize::MAX),
            close_before_grant: false,
            expected: ExpectedCreditErr::CreditOverflow,
        },
        CreditStepCase {
            name: "grant_after_close_fails_closed",
            initial: 4,
            grant: Some(1),
            close_before_grant: true,
            expected: ExpectedCreditErr::Closed,
        },
    ];

    for case in cases {
        let q = match BoundedCreditQueue::<u64>::new(case.initial) {
            Ok(q) => q,
            Err(e) => {
                assert_eq!(
                    classify_err::<()>(Err(e)),
                    case.expected,
                    "case `{}` initial check mismatch",
                    case.name
                );
                continue;
            }
        };
        if case.close_before_grant {
            q.close();
        }
        if let Some(delta) = case.grant {
            let before = q.available_credits();
            let got = classify_err(q.grant(delta));
            assert_eq!(got, case.expected, "case `{}` grant mismatch", case.name);
            if got != ExpectedCreditErr::Ok && !case.close_before_grant {
                assert_eq!(
                    q.available_credits(),
                    before,
                    "case `{}` failed grant must not mutate credits",
                    case.name
                );
            }
        } else {
            assert_eq!(ExpectedCreditErr::Ok, case.expected, "case `{}`", case.name);
        }
    }
}

// =========================================================================
// 3. Property / Reference-Model Equivalence & Miri Verification
// =========================================================================

#[test]
fn miri_bounded_credit_queue_roundtrip_and_overflow_bounds() {
    let mut cx = TaskContext::from_waker(Waker::noop());
    let mut rng = SplitMix64(0xC02D_1557_EA40_0007);
    let q = BoundedCreditQueue::<u64>::new(4).expect("valid initial credit");
    let mut model = RefCreditModel::new(4);

    for step in 0..192u64 {
        match rng.next_u64() % 4 {
            0 => {
                // Poll send once against model
                let mut fut = Box::pin(q.send(step));
                let poll = Pin::new(&mut fut).poll(&mut cx);
                match model.try_send(step) {
                    Ok(true) => assert!(matches!(poll, Poll::Ready(Ok(())))),
                    Ok(false) => assert!(matches!(poll, Poll::Pending)),
                    Err(()) => assert!(matches!(poll, Poll::Ready(Err(CordisStreamError::Closed)))),
                }
            }
            1 => {
                // Poll recv once against model
                let mut fut = Box::pin(q.recv());
                let poll = Pin::new(&mut fut).poll(&mut cx);
                match model.try_recv() {
                    Some(Some(v)) => {
                        assert!(matches!(poll, Poll::Ready(Ok(Some(got))) if got == v))
                    }
                    Some(None) => assert!(matches!(poll, Poll::Ready(Ok(None)))),
                    None => assert!(matches!(poll, Poll::Pending)),
                }
            }
            2 => {
                let delta = match rng.next_u64() % 5 {
                    0 => 0,
                    1 => MAX_STREAM_CREDIT_USIZE,
                    _ => ((rng.next_u64() % 3) + 1) as usize,
                };
                assert_eq!(q.grant(delta).is_ok(), model.grant(delta).is_ok());
            }
            _ => {
                assert_eq!(q.available_credits(), model.credits);
            }
        }
    }

    // Finish sender -> buffered items still drain cleanly before EOF None.
    q.finish_sender();
    model.sender_finished = true;
    loop {
        let mut fut = Box::pin(q.recv());
        let Poll::Ready(Ok(got)) = Pin::new(&mut fut).poll(&mut cx) else {
            panic!("finished sender must never suspend recv");
        };
        assert_eq!(Some(got), model.try_recv());
        if got.is_none() {
            break;
        }
    }
}

// =========================================================================
// 4. Shared Capability Race & RxTransferState Transitions
// =========================================================================

#[cfg(not(miri))]
cordis_test! {
async fn concurrent_open_streams_share_single_capability_occurrence_and_transfer_rx_atomically() {
    let root = CoreContext::new();
    let (h_a, fctx_a) = spawn_fctx(&root, "stream.owner.a").await;
    let (h_b, fctx_b) = spawn_fctx(&root, "stream.owner.b").await;

    let closed_callbacks = Arc::new(AtomicUsize::new(0));
    let mut anchors = Vec::new();
    for _ in 0..8 {
        let cb_count = Arc::clone(&closed_callbacks);
        anchors.push(
            CoreStreamAnchor::open_on_foreign_context(
                &fctx_a,
                4,
                Box::new(move || {
                    cb_count.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .expect("anchor open"),
        );
    }
    let snap = fctx_a.portable_capability_snapshot().expect("snapshot");
    assert_eq!(
        snap.resources, 1,
        "all streams on one Fiber generation must share exactly one capability occurrence"
    );
    assert_eq!(snap.streams, 8);
    drop(anchors);

    // Reject zero and > MAX_STREAM_CREDIT on HostStreamRegistry and CordisStreamHub.
    let reg = HostStreamRegistry::for_context(&fctx_a).expect("registry");
    assert!(matches!(
        reg.open_wire_stream(&fctx_a, 0, CordisStreamLimits::default()),
        Err(CordisStreamError::Codec(_))
    ));
    assert!(matches!(
        reg.open_wire_stream(&fctx_a, MAX_STREAM_CREDIT + 1, CordisStreamLimits::default()),
        Err(CordisStreamError::Capability(PortableCapabilityError::CreditOverflow))
    ));
    let bad_hub = CordisStreamHub::new(
        &fctx_a,
        CordisStreamLimits {
            max_concurrent_streams: 4,
            max_frame_bytes: 64,
            initial_credit: MAX_STREAM_CREDIT_USIZE + 1,
        },
    )
    .unwrap();
    assert!(matches!(
        bad_hub.open_stream::<u32>(),
        Err(CordisStreamError::Capability(PortableCapabilityError::CreditOverflow))
    ));
    assert_eq!(bad_hub.active_streams(), 0);

    // Verify RxTransferState: Owned(A) -> prepare_export_rx -> InTransit -> claim_rx(B) -> Owned(B)
    let fiber_a = fctx_a.fiber_projection().unwrap().fiber_id().clone();
    let fiber_b = fctx_b.fiber_projection().unwrap().fiber_id().clone();
    let (tx1, rx1) = reg
        .open_wire_stream(&fctx_a, 2, CordisStreamLimits::default())
        .expect("open wire stream");

    // Wrong fiber cannot export rx1.
    assert!(matches!(
        reg.prepare_export_rx(&fiber_b, rx1),
        Err(CordisStreamError::Capability(PortableCapabilityError::MissingOwnedClaim))
    ));

    let token = reg
        .prepare_export_rx(&fiber_a, rx1)
        .expect("owner prepares export");
    assert_ne!(token, 0);

    // Double export & unclaimed recv/grant are rejected while InTransit.
    assert!(matches!(
        reg.prepare_export_rx(&fiber_a, rx1),
        Err(CordisStreamError::Capability(PortableCapabilityError::DuplicateOwnedClaim))
    ));
    assert!(matches!(
        reg.recv(rx1).await,
        Err(CordisStreamError::Capability(PortableCapabilityError::MissingOwnedClaim))
    ));
    assert!(matches!(
        reg.grant(rx1, 1),
        Err(CordisStreamError::Capability(PortableCapabilityError::MissingOwnedClaim))
    ));
    assert!(matches!(
        reg.claim_rx(fiber_b.clone(), rx1, token ^ 1),
        Err(CordisStreamError::Capability(PortableCapabilityError::MissingOwnedClaim))
    ));

    // Destination claims with matching token -> close_if_unclaimed becomes a safe no-op.
    reg.claim_rx(fiber_b.clone(), rx1, token)
        .expect("claim_rx succeeds");
    reg.close_if_unclaimed(rx1, token)
        .expect("close_if_unclaimed after claim is no-op");
    assert!(reg.is_live(rx1));

    reg.send(tx1, WireCodec::Json, AbiBytes::from_slice(b"42"))
        .await
        .expect("send frame");
    let (codec, frame) = reg.recv(rx1).await.unwrap().expect("frame");
    assert_eq!(codec, WireCodec::Json);
    assert_eq!(frame.as_slice(), b"42");
    reg.close(tx1).unwrap();
    assert!(reg.recv(rx1).await.unwrap().is_none());
    assert!(!reg.is_live(rx1));

    // Unclaimed export rollback closes rx_handle deterministically.
    let (_tx2, rx2) = reg
        .open_wire_stream(&fctx_a, 2, CordisStreamLimits::default())
        .expect("open wire stream 2");
    let tok2 = reg.prepare_export_rx(&fiber_a, rx2).unwrap();
    reg.close_if_unclaimed(rx2, tok2)
        .expect("rollback unclaimed rx2");
    assert!(!reg.is_live(rx2));

    // Exercise grant(0), grant(MAX_STREAM_CREDIT + 1), oversized send, and NativeBridge recv Err/Panicked/oversized.
    let (tx3, rx3) = reg
        .open_wire_stream(
            &fctx_a,
            2,
            CordisStreamLimits {
                max_concurrent_streams: 8,
                max_frame_bytes: 8,
                initial_credit: 2,
            },
        )
        .expect("open small-frame wire stream");
    assert!(matches!(
        reg.grant(rx3, 0),
        Err(CordisStreamError::Codec(_))
    ));
    assert!(matches!(
        reg.grant(rx3, MAX_STREAM_CREDIT + 1),
        Err(CordisStreamError::Capability(PortableCapabilityError::CreditOverflow))
    ));
    assert!(matches!(
        reg.send(tx3, WireCodec::Json, AbiBytes::from_slice(b"0123456789")).await,
        Err(CordisStreamError::FrameTooLarge { len: 10, limit: 8 })
    ));
    reg.close(tx3).unwrap();
    let _ = reg.close(rx3);

    struct MockNativeRx(u8);
    impl cordis_plugin_abi::core_bridge::WireStreamRxOps for MockNativeRx {
        fn recv_wire(
            &self,
            codec: WireCodec,
        ) -> cordis_plugin_abi::stabby_v1::AbiFuture<
            cordis_plugin_abi::stabby_v1::stabby::option::Option<
                cordis_plugin_abi::stabby_v1::AbiEnvelope,
            >,
        > {
            use cordis_plugin_abi::stabby_v1::{
                AbiEnvelope, AbiError, AbiFuture, AbiOutcome, AbiStr, stabby::option::Option as StabbyOption,
            };
            match self.0 {
                0 => AbiFuture::ok(StabbyOption::Some(AbiEnvelope {
                    codec,
                    payload: AbiBytes::from_slice(b"0123456789"),
                })),
                1 => AbiFuture::err(AbiError::invalid_arg("bad-rx")),
                _ => AbiFuture::ready(AbiOutcome::Panicked(AbiStr::from("rx-panic"))),
            }
        }
        fn grant(&self, _credit: u32) -> Result<(), cordis_plugin_abi::stabby_v1::AbiError> {
            Ok(())
        }
        fn close(&self) -> Result<(), cordis_plugin_abi::stabby_v1::AbiError> {
            Ok(())
        }
    }
    for (mode, expect_too_large) in [(0u8, true), (1u8, false), (2u8, false)] {
        let nrx = reg
            .register_native_rx(
                &root,
                Arc::new(MockNativeRx(mode)),
                WireCodec::Json,
                CordisStreamLimits {
                    max_concurrent_streams: 8,
                    max_frame_bytes: 4,
                    initial_credit: 2,
                },
            )
            .expect("register mock native rx");
        let res = reg.recv(nrx).await;
        if expect_too_large {
            assert!(matches!(res, Err(CordisStreamError::FrameTooLarge { .. })));
        } else {
            assert!(matches!(res, Err(CordisStreamError::Codec(_))));
        }
        reg.close(nrx).unwrap();
    }

    assert!(matches!(
        reg.claim_rx(fiber_a.clone(), rx1, 0),
        Err(CordisStreamError::Capability(PortableCapabilityError::MissingOwnedClaim))
    ));
    assert!(matches!(
        reg.open_wire_stream(&fctx_a, 0, CordisStreamLimits::default()),
        Err(CordisStreamError::Codec(_))
    ));
    let cap1_limits = CordisStreamLimits {
        max_concurrent_streams: 1,
        max_frame_bytes: 64,
        initial_credit: 2,
    };
    let (c_tx1, c_rx1) = reg
        .open_wire_stream(&fctx_a, 2, cap1_limits)
        .expect("first stream within limit 1");
    assert!(matches!(
        reg.open_wire_stream(&fctx_a, 2, cap1_limits),
        Err(CordisStreamError::MaxConcurrentStreamsExceeded { limit: 1 })
    ));
    reg.close(c_tx1).unwrap();
    reg.close(c_rx1).unwrap();

    // Exact MAX_STREAM_CREDIT boundaries across CoreStreamAnchor, CordisStreamHub,
    // HostStreamRegistry::open_wire_stream_inner, and HostStreamRegistry::grant.
    for seed in [0_u64, 1, 0x1234_5678_9abc_def0, 0xfedc_ba98_7654_3210, u64::MAX] {
        assert_eq!(
            HostStreamRegistry::splitmix64(seed),
            SplitMix64(seed).next_u64()
        );
    }

    let anchor_exact =
        CoreStreamAnchor::open_on_foreign_context(&fctx_a, MAX_STREAM_CREDIT_USIZE, Box::new(|| {}))
            .expect("exact MAX_STREAM_CREDIT_USIZE anchor succeeds");
    drop(anchor_exact);
    assert!(matches!(
        CoreStreamAnchor::open_on_foreign_context(
            &fctx_a,
            MAX_STREAM_CREDIT_USIZE + 1,
            Box::new(|| {}),
        ),
        Err(CordisStreamError::Capability(
            PortableCapabilityError::CreditOverflow
        ))
    ));

    let hub_exact = CordisStreamHub::new(
        &fctx_a,
        CordisStreamLimits {
            max_concurrent_streams: 4,
            max_frame_bytes: 64,
            initial_credit: MAX_STREAM_CREDIT_USIZE,
        },
    )
    .expect("hub exact");
    let (h_tx, h_rx) = hub_exact
        .open_stream::<u32>()
        .expect("hub exact MAX_STREAM_CREDIT_USIZE succeeds");
    drop((h_tx, h_rx));
    for over_credit in [MAX_STREAM_CREDIT_USIZE + 1, MAX_STREAM_CREDIT_USIZE + 2] {
        let hub_over = CordisStreamHub::new(
            &fctx_a,
            CordisStreamLimits {
                max_concurrent_streams: 4,
                max_frame_bytes: 64,
                initial_credit: over_credit,
            },
        )
        .expect("hub over");
        assert!(matches!(
            hub_over.open_stream::<u32>(),
            Err(CordisStreamError::Capability(
                PortableCapabilityError::CreditOverflow
            ))
        ));
    }

    let (m_tx, m_rx) = reg
        .open_wire_stream(&fctx_a, MAX_STREAM_CREDIT, CordisStreamLimits::default())
        .expect("exact MAX_STREAM_CREDIT wire stream succeeds");
    reg.close(m_tx).unwrap();
    reg.close(m_rx).unwrap();
    assert!(matches!(
        reg.open_wire_stream(
            &fctx_a,
            MAX_STREAM_CREDIT + 1,
            CordisStreamLimits::default(),
        ),
        Err(CordisStreamError::Capability(
            PortableCapabilityError::CreditOverflow
        ))
    ));

    // Exact max_frame_bytes boundary on send and NativeBridge recv, plus exact
    // MAX_STREAM_CREDIT grant boundary and unknown-handle CreditOverflow precedence.
    let exact4_limits = CordisStreamLimits {
        max_concurrent_streams: 4,
        max_frame_bytes: 4,
        initial_credit: 1,
    };
    let (e_tx, e_rx) = reg
        .open_wire_stream(&fctx_a, 1, exact4_limits)
        .expect("open 1-credit 4-byte stream");
    reg.send(e_tx, WireCodec::Json, AbiBytes::from_slice(b"0123"))
        .await
        .expect("exact 4-byte frame succeeds");
    assert!(matches!(
        reg.send(e_tx, WireCodec::Json, AbiBytes::from_slice(b"01234"))
            .await,
        Err(CordisStreamError::FrameTooLarge { len: 5, limit: 4 })
    ));
    let (_, got_4) = reg.recv(e_rx).await.unwrap().expect("frame available");
    assert_eq!(got_4.as_slice(), b"0123");
    reg.grant(e_rx, MAX_STREAM_CREDIT)
        .expect("granting exact MAX_STREAM_CREDIT to drained queue succeeds");
    assert!(matches!(
        reg.grant(u64::MAX - 7, MAX_STREAM_CREDIT + 1),
        Err(CordisStreamError::Capability(
            PortableCapabilityError::CreditOverflow
        ))
    ));
    assert!(matches!(
        reg.grant(u64::MAX - 7, MAX_STREAM_CREDIT),
        Err(CordisStreamError::InvalidHandle(_))
    ));

    // alloc_id collision skipping across both tx_table and rx_table.
    {
        use std::hash::BuildHasher;
        let sample_tx = reg.tx_table.lock().get(&e_tx).cloned().expect("sample tx");
        let sample_rx = reg.rx_table.lock().get(&e_rx).cloned().expect("sample rx");
        let seq1 = reg.next_id.load(Ordering::Relaxed);
        let tok1 = HostStreamRegistry::splitmix64(reg.hash_builder.hash_one((seq1, reg.id_seed)));
        let tok2 =
            HostStreamRegistry::splitmix64(reg.hash_builder.hash_one((seq1 + 1, reg.id_seed)));
        let tok3 =
            HostStreamRegistry::splitmix64(reg.hash_builder.hash_one((seq1 + 2, reg.id_seed)));
        reg.tx_table.lock().insert(tok1, sample_tx);
        reg.rx_table.lock().insert(tok2, sample_rx);
        let allocated = reg.alloc_id();
        reg.tx_table.lock().remove(&tok1);
        reg.rx_table.lock().remove(&tok2);
        assert_eq!(allocated, tok3);
    }
    reg.close(e_tx).unwrap();
    reg.close(e_rx).unwrap();

    let nrx_exact = reg
        .register_native_rx(
            &root,
            Arc::new(MockNativeRx(0)),
            WireCodec::Json,
            CordisStreamLimits {
                max_concurrent_streams: 8,
                max_frame_bytes: 10,
                initial_credit: 2,
            },
        )
        .expect("register exact-10-byte mock native rx");
    let (_, nrx_bytes) = reg
        .recv(nrx_exact)
        .await
        .expect("exact 10-byte NativeBridge frame succeeds")
        .expect("some frame");
    assert_eq!(nrx_bytes.as_slice(), b"0123456789");
    reg.close(nrx_exact).unwrap();

    // Multi-stream HostStreamSlotPermit::drop (*count == 2 -> 1 -> removed).
    let cap2_limits = CordisStreamLimits {
        max_concurrent_streams: 2,
        max_frame_bytes: 64,
        initial_credit: 2,
    };
    reg.close(tx1).unwrap();
    let _ = reg.close(rx1);
    assert!(
        !reg.owner_streams.lock().contains_key(&fiber_a),
        "all prior fiber_a streams closed"
    );
    let (p1_tx, p1_rx) = reg
        .open_wire_stream(&fctx_a, 2, cap2_limits)
        .expect("slot 1 of 2");
    let (p2_tx, p2_rx) = reg
        .open_wire_stream(&fctx_a, 2, cap2_limits)
        .expect("slot 2 of 2");
    assert_eq!(reg.owner_streams.lock().get(&fiber_a).copied(), Some(2));
    reg.close(p1_tx).unwrap();
    reg.close(p1_rx).unwrap();
    assert_eq!(reg.owner_streams.lock().get(&fiber_a).copied(), Some(1));
    let (p3_tx, p3_rx) = reg
        .open_wire_stream(&fctx_a, 2, cap2_limits)
        .expect("re-occupy slot 2 of 2");
    assert!(matches!(
        reg.open_wire_stream(&fctx_a, 2, cap2_limits),
        Err(CordisStreamError::MaxConcurrentStreamsExceeded { limit: 2 })
    ));
    reg.close(p2_tx).unwrap();
    reg.close(p2_rx).unwrap();
    reg.close(p3_tx).unwrap();
    reg.close(p3_rx).unwrap();
    assert!(!reg.owner_streams.lock().contains_key(&fiber_a));

    h_b.dispose().await.unwrap();
    h_a.dispose().await.unwrap();
    assert!(reg
        .open_wire_stream(&fctx_a, 2, CordisStreamLimits::default())
        .is_err());
}
}
