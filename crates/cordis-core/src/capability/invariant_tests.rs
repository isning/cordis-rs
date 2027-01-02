//! Table-driven capability envelope, waiter queue, terminal arbitration, and
//! stream credit conservation invariant tests.
use super::stream::{
    STREAM_CREDIT_OP_CLOSE_DRAIN, STREAM_CREDIT_OP_COMMIT_SEND, STREAM_CREDIT_OP_CONSUME_ITEM,
    STREAM_CREDIT_OP_GRANT, SendWaiterQueue, step_stream_credit_conservation,
};
use super::*;
use crate::service::{
    PortableCallReservation, PortableExecutionDomain, PortableServiceEndpoint,
    PortableServiceFailure, PortableServiceFuture, PortableValueNode, ServiceName,
};
use crate::test_harness::{self as harness, SplitMix64, cordis_test};
use crate::{Context, FiberHandle, Plugin, PreparedPlugin};
use std::convert::Infallible;
use std::sync::atomic::Ordering;

// ============================================================================
// 1. Runner & Rig
// ============================================================================

struct CaptureFiberContext(Arc<Mutex<Option<Context>>>);
impl Plugin for CaptureFiberContext {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, _config: ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, context: Context, _prepared: &()) -> Result<(), Infallible> {
        *self.0.lock() = Some(context);
        Ok(())
    }
}

async fn spawn_bound_context(root: &Context) -> (FiberHandle, ForeignContextCapability) {
    let slot = Arc::new(Mutex::new(None));
    let handle = root
        .spawn(PreparedPlugin::from_input(
            CaptureFiberContext(slot.clone()),
            (),
        ))
        .await
        .expect("spawn test fiber");
    let ctx = slot.lock().take().expect("captured fiber context");
    let foreign = ForeignContextCapability::capture(&ctx).expect("capture foreign capability");
    foreign
        .bind_portable_execution_domain(PortableExecutionDomain::reentrant())
        .expect("bind reentrant domain");
    (handle, foreign)
}

fn contract(name: &str, tag: u8) -> PortableContract {
    PortableContract::new("cordis.core", "invariant", name, "1.0.0", [tag; 32])
        .expect("valid contract coordinate")
}

fn u64_packet(value: u64) -> ValuePacket {
    ValuePacket {
        root: 0,
        nodes: vec![PortableValueNode::Unsigned(value)],
    }
}

fn issue_noop(foreign: &ForeignContextCapability, name: &str, tag: u8) -> PortableCapabilityOwned {
    let endpoint: Arc<dyn PortableCapabilityEndpoint> =
        Arc::new(|request| async move { Ok(request) });
    foreign
        .issue_portable_capability(contract(name, tag), endpoint)
        .expect("issue portable capability")
}
type AdmittedClaimCounts = (usize, usize, usize, usize);

struct MultiClaimEchoEndpoint {
    refuse: bool,
    captured: Arc<Mutex<Option<AdmittedClaimCounts>>>,
}
impl PortableServiceEndpoint for MultiClaimEchoEndpoint {
    fn invoke(&self, request: ValuePacket) -> PortableServiceFuture {
        Box::pin(async move { Ok(request) })
    }
    fn reserve_call(
        &self,
        _envelope: &PortableCallEnvelope,
    ) -> Result<PortableCallReservation, PortableServiceFailure> {
        if self.refuse {
            return Err(PortableServiceFailure {
                code: "invariant/refused".into(),
                message: "pre-commit refusal".into(),
                receipt: None,
                status: None,
            });
        }
        let captured = self.captured.clone();
        Ok(PortableCallReservation::new(move |admitted| {
            let (value, owned, borrowed, senders, receivers) = admitted.into_parts();
            *captured.lock() = Some((owned.len(), borrowed.len(), senders.len(), receivers.len()));
            Box::pin(async move {
                for item in owned {
                    item.release()
                        .await
                        .expect("release transferred capability");
                }
                drop(borrowed);
                drop(senders);
                for rx in receivers {
                    rx.close().await.expect("close transferred receiver");
                }
                Ok(value)
            })
        }))
    }
}

#[test]
fn verus_stream_credit_spec_anchor_table_holds() {
    let mut failures = Vec::new();
    for case in STREAM_CREDIT_CONSERVATION_SPEC_ANCHOR_CASES {
        let actual = step_stream_credit_conservation(
            case.local_credits,
            case.ledger_credits,
            case.ledger_items,
            case.op,
            case.delta,
        );
        if actual != case.expected {
            failures.push(format!(
                "case `{}`: expected {:?}, got {:?}",
                case.name, case.expected, actual
            ));
        }
        if case.op == STREAM_CREDIT_OP_COMMIT_SEND
            && let Some((_, next_credits, next_items)) = actual
            && next_credits + next_items != case.ledger_credits + case.ledger_items
        {
            failures.push(format!(
                "case `{}` broke credit+item sum conservation",
                case.name
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn send_waiter_queue_thousand_cancels_preserves_monotonic_fifo() {
    assert_send_waiter_queue_thousand_cancels_fifo();
}

cordis_test! {
    async fn call_envelope_dedup_scale_and_five_tuple_parts_table_holds() {
        run_call_envelope_dedup_scale_table().await;
    }
    async fn capability_envelope_caches_value_validation_once() {
        run_envelope_validation_cache_probe().await;
    }
    async fn live_stream_cancellation_fifo_and_zero_credit_grant_race_hold() {
        assert_live_stream_cancellation_fifo_and_zero_credit_grant().await;
    }
    async fn splitmix64_ledger_conservation_reference_model_holds() {
        run_splitmix64_ledger_conservation_probe().await;
    }
}

// ============================================================================
// 2. Positive & Single-Field Perturbation Table
// ============================================================================

struct StreamCreditConservationSpecAnchorCase {
    name: &'static str,
    local_credits: usize,
    ledger_credits: usize,
    ledger_items: usize,
    op: u8,
    delta: usize,
    expected: Option<(usize, usize, usize)>,
}

const STREAM_CREDIT_CONSERVATION_SPEC_ANCHOR_CASES: &[StreamCreditConservationSpecAnchorCase] = &[
    StreamCreditConservationSpecAnchorCase {
        name: "grant_zero_from_zero",
        local_credits: 0,
        ledger_credits: 0,
        ledger_items: 0,
        op: STREAM_CREDIT_OP_GRANT,
        delta: 0,
        expected: Some((0, 0, 0)),
    },
    StreamCreditConservationSpecAnchorCase {
        name: "grant_positive_increments_both_credit_counters",
        local_credits: 2,
        ledger_credits: 10,
        ledger_items: 4,
        op: STREAM_CREDIT_OP_GRANT,
        delta: 5,
        expected: Some((7, 15, 4)),
    },
    StreamCreditConservationSpecAnchorCase {
        name: "grant_exact_usize_max_ceiling_admitted",
        local_credits: usize::MAX - 8,
        ledger_credits: usize::MAX - 8,
        ledger_items: 1,
        op: STREAM_CREDIT_OP_GRANT,
        delta: 8,
        expected: Some((usize::MAX, usize::MAX, 1)),
    },
    StreamCreditConservationSpecAnchorCase {
        name: "grant_local_overflow_rejected",
        local_credits: usize::MAX,
        ledger_credits: 10,
        ledger_items: 0,
        op: STREAM_CREDIT_OP_GRANT,
        delta: 1,
        expected: None,
    },
    StreamCreditConservationSpecAnchorCase {
        name: "grant_ledger_overflow_rejected",
        local_credits: 0,
        ledger_credits: usize::MAX - 3,
        ledger_items: 0,
        op: STREAM_CREDIT_OP_GRANT,
        delta: 4,
        expected: None,
    },
    StreamCreditConservationSpecAnchorCase {
        name: "commit_send_conserves_credits_plus_items",
        local_credits: 3,
        ledger_credits: 9,
        ledger_items: 2,
        op: STREAM_CREDIT_OP_COMMIT_SEND,
        delta: 1,
        expected: Some((2, 8, 3)),
    },
    StreamCreditConservationSpecAnchorCase {
        name: "commit_send_zero_local_credit_rejected",
        local_credits: 0,
        ledger_credits: 5,
        ledger_items: 0,
        op: STREAM_CREDIT_OP_COMMIT_SEND,
        delta: 1,
        expected: None,
    },
    StreamCreditConservationSpecAnchorCase {
        name: "commit_send_zero_ledger_credit_rejected",
        local_credits: 1,
        ledger_credits: 0,
        ledger_items: 0,
        op: STREAM_CREDIT_OP_COMMIT_SEND,
        delta: 1,
        expected: None,
    },
    StreamCreditConservationSpecAnchorCase {
        name: "commit_send_items_overflow_rejected",
        local_credits: 1,
        ledger_credits: 1,
        ledger_items: usize::MAX,
        op: STREAM_CREDIT_OP_COMMIT_SEND,
        delta: 1,
        expected: None,
    },
    StreamCreditConservationSpecAnchorCase {
        name: "consume_item_decrements_ledger_items_only",
        local_credits: 4,
        ledger_credits: 12,
        ledger_items: 3,
        op: STREAM_CREDIT_OP_CONSUME_ITEM,
        delta: 1,
        expected: Some((4, 12, 2)),
    },
    StreamCreditConservationSpecAnchorCase {
        name: "consume_item_empty_rejected",
        local_credits: 4,
        ledger_credits: 12,
        ledger_items: 0,
        op: STREAM_CREDIT_OP_CONSUME_ITEM,
        delta: 1,
        expected: None,
    },
    StreamCreditConservationSpecAnchorCase {
        name: "close_drain_releases_local_credits_and_queued_items",
        local_credits: 6,
        ledger_credits: 10,
        ledger_items: 7,
        op: STREAM_CREDIT_OP_CLOSE_DRAIN,
        delta: 5,
        expected: Some((0, 4, 2)),
    },
    StreamCreditConservationSpecAnchorCase {
        name: "close_drain_credit_underflow_rejected",
        local_credits: 6,
        ledger_credits: 5,
        ledger_items: 2,
        op: STREAM_CREDIT_OP_CLOSE_DRAIN,
        delta: 1,
        expected: None,
    },
    StreamCreditConservationSpecAnchorCase {
        name: "unknown_opcode_fail_closed",
        local_credits: 2,
        ledger_credits: 2,
        ledger_items: 2,
        op: 99,
        delta: 1,
        expected: None,
    },
];

struct EnvelopeDedupScaleCase {
    name: &'static str,
    transfers: usize,
    borrows: usize,
    senders: usize,
    receivers: usize,
    expect_spilled_hash_set: bool,
}

const ENVELOPE_DEDUP_SCALE_CASES: &[EnvelopeDedupScaleCase] = &[
    EnvelopeDedupScaleCase {
        name: "zero_claims_inline",
        transfers: 0,
        borrows: 0,
        senders: 0,
        receivers: 0,
        expect_spilled_hash_set: false,
    },
    EnvelopeDedupScaleCase {
        name: "single_transfer_inline",
        transfers: 1,
        borrows: 0,
        senders: 1,
        receivers: 0,
        expect_spilled_hash_set: false,
    },
    EnvelopeDedupScaleCase {
        name: "eight_claims_exact_inline_ceiling",
        transfers: 4,
        borrows: 4,
        senders: 1,
        receivers: 1,
        expect_spilled_hash_set: false,
    },
    EnvelopeDedupScaleCase {
        name: "nine_claims_spills_once_to_hash_set",
        transfers: 5,
        borrows: 4,
        senders: 0,
        receivers: 1,
        expect_spilled_hash_set: true,
    },
    EnvelopeDedupScaleCase {
        name: "thirty_two_claims_hash_set_dedup_and_admit",
        transfers: 16,
        borrows: 16,
        senders: 2,
        receivers: 2,
        expect_spilled_hash_set: true,
    },
];

async fn run_call_envelope_dedup_scale_table() {
    let root = Context::new();
    let (provider_h, provider_foreign) = spawn_bound_context(&root).await;
    let (caller_h, caller_foreign) = spawn_bound_context(&root).await;
    let svc_contract = contract("multi-claim-svc", 0x41);
    let refuse_svc_name = ServiceName::new("invariant.refuse");
    let admit_svc_name = ServiceName::new("invariant.admit");
    let captured = Arc::new(Mutex::new(None));
    let _refuse_pub = provider_foreign
        .provide_portable(
            refuse_svc_name.clone(),
            svc_contract.clone(),
            Arc::new(MultiClaimEchoEndpoint {
                refuse: true,
                captured: captured.clone(),
            }),
        )
        .expect("publish refusing endpoint");
    let _admit_pub = provider_foreign
        .provide_portable(
            admit_svc_name.clone(),
            svc_contract.clone(),
            Arc::new(MultiClaimEchoEndpoint {
                refuse: false,
                captured: captured.clone(),
            }),
        )
        .expect("publish admitting endpoint");
    let refuse_ref = caller_foreign
        .try_portable(&refuse_svc_name, &svc_contract)
        .expect("resolve refusing service");
    let admit_ref = caller_foreign
        .try_portable(&admit_svc_name, &svc_contract)
        .expect("resolve admitting service");
    let mut failures = Vec::new();
    for case in ENVELOPE_DEDUP_SCALE_CASES {
        let mut owned_transfers = Vec::with_capacity(case.transfers);
        for idx in 0..case.transfers {
            owned_transfers.push(issue_noop(&caller_foreign, "xfer", (idx % 250 + 1) as u8));
        }
        let mut borrow_owners = Vec::with_capacity(case.borrows);
        for idx in 0..case.borrows {
            borrow_owners.push(issue_noop(&caller_foreign, "bor", (idx % 250 + 1) as u8));
        }
        let stream_anchor = issue_noop(&provider_foreign, "stream-anchor", 0xFE);
        let anchor_ref = stream_anchor
            .borrow(&caller_foreign)
            .expect("borrow stream anchor");
        let mut env = PortableCallEnvelope::new(u64_packet(case.transfers as u64));
        let mut retained_halves: Vec<(
            Option<PortableStreamSender>,
            Option<PortableStreamReceiver>,
        )> = Vec::new();
        for (pos, item) in owned_transfers.into_iter().enumerate() {
            if pos == 0 {
                let dup_borrow = item.stage_borrow();
                let staged = item.stage_call_transfer();
                assert!(
                    staged.value.nodes.is_empty(),
                    "stage_call_transfer must not allocate nodes"
                );
                env = env.attach_transfer(staged).ok().expect("unique transfer");
                match env.attach_borrow(dup_borrow) {
                    Ok(unexpected) => {
                        failures.push(format!("{}: duplicate borrow accepted", case.name));
                        env = unexpected;
                    }
                    Err((recovered, _)) => env = recovered,
                }
            } else {
                env = env
                    .attach_transfer(item.stage_call_transfer())
                    .ok()
                    .expect("unique transfer");
            }
        }
        for (pos, owner) in borrow_owners.iter().enumerate() {
            env = env
                .attach_borrow(owner.stage_borrow())
                .ok()
                .expect("unique borrow");
            if pos + 1 == case.borrows {
                match env.attach_borrow(owner.stage_borrow()) {
                    Ok(unexpected) => {
                        failures.push(format!("{}: final duplicate borrow accepted", case.name));
                        env = unexpected;
                    }
                    Err((recovered, _)) => env = recovered,
                }
            }
        }
        for _ in 0..case.senders {
            let (tx, rx) = anchor_ref.open_stream(1).expect("open sender stream");
            env = env.attach_stream_sender(tx.stage_transfer());
            retained_halves.push((None, Some(rx)));
        }
        for _ in 0..case.receivers {
            let (tx, rx) = anchor_ref.open_stream(1).expect("open receiver stream");
            env = env.attach_stream_receiver(rx.stage_transfer());
            retained_halves.push((Some(tx), None));
        }
        if env.has_spilled_dedup_set() != case.expect_spilled_hash_set {
            failures.push(format!(
                "{}: expected spilled_hash_set={}, got {}",
                case.name,
                case.expect_spilled_hash_set,
                env.has_spilled_dedup_set()
            ));
        }
        if env.transfer_contracts().len() != case.transfers
            || env.borrow_contracts().len() != case.borrows
        {
            failures.push(format!("{}: ExactSizeIterator length mismatch", case.name));
        }
        if case.transfers + case.borrows + case.senders + case.receivers > 0 {
            let err = refuse_ref
                .invoke_call(env)
                .await
                .expect_err("refuse endpoint must reject pre-commit");
            let (_, recovery) = err.into_recovery();
            let (val, rec_xfers, rec_borrows, rec_txs, rec_rxs) =
                recovery.expect("pre-commit recovery present").into_parts();
            if rec_xfers.len() != case.transfers
                || rec_borrows.len() != case.borrows
                || rec_txs.len() != case.senders
                || rec_rxs.len() != case.receivers
            {
                failures.push(format!("{}: recovery 5-tuple count mismatch", case.name));
            }
            let mut restaged = PortableCallEnvelope::new(val);
            for t in rec_xfers {
                let (_, owner) = t.rollback();
                restaged = restaged
                    .attach_transfer(owner.stage_call_transfer())
                    .ok()
                    .expect("restage transfer");
            }
            for b in rec_borrows {
                restaged = restaged.attach_borrow(b).ok().expect("restage borrow");
            }
            for tx in rec_txs {
                restaged = restaged.attach_stream_sender(tx.rollback().stage_transfer());
            }
            for rx in rec_rxs {
                restaged = restaged.attach_stream_receiver(rx.rollback().stage_transfer());
            }
            let echoed = admit_ref
                .invoke_call(restaged)
                .await
                .unwrap_or_else(|_| panic!("{}: admit call failed", case.name));
            if echoed != u64_packet(case.transfers as u64) {
                failures.push(format!("{}: echoed payload mismatch", case.name));
            }
            if *captured.lock()
                != Some((case.transfers, case.borrows, case.senders, case.receivers))
            {
                failures.push(format!("{}: admitted 5-tuple counts mismatch", case.name));
            }
        }
        for (tx, rx) in retained_halves {
            drop(tx);
            if let Some(rx) = rx {
                let _ = rx.close().await;
            }
        }
        for owner in borrow_owners {
            owner.release().await.expect("release borrow owner");
        }
        drop(anchor_ref);
        stream_anchor
            .release()
            .await
            .expect("release stream anchor");
    }
    provider_h.dispose().await.expect("dispose provider");
    caller_h.dispose().await.expect("dispose caller");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// ============================================================================
// 3. Boundary & Fail-Closed Value-Validation Cache Probe
// ============================================================================

async fn run_envelope_validation_cache_probe() {
    let root = Context::new();
    let (h, foreign) = spawn_bound_context(&root).await;
    let first = issue_noop(&foreign, "cache-a", 1);
    let second = issue_noop(&foreign, "cache-b", 2);
    let env = first
        .into_envelope(ValuePacket {
            root: 0,
            nodes: vec![
                PortableValueNode::Sequence(vec![1]),
                PortableValueNode::Unit,
            ],
        })
        .expect("stage envelope");
    assert!(!env.value_validated.load(Ordering::Acquire));
    env.validate().expect("first validate succeeds");
    assert!(env.value_validated.load(Ordering::Acquire));
    let env = env.attach_owned(second).expect("attach second claim");
    assert!(env.value_validated.load(Ordering::Acquire));
    let (_, claims) = env
        .take_all(&[contract("cache-a", 1), contract("cache-b", 2)])
        .expect("take_all after cached validate");
    for c in claims {
        c.release().await.expect("release cached claim");
    }
    let cyclic_claim = issue_noop(&foreign, "cache-cyclic", 3);
    let cyclic_env = cyclic_claim
        .into_envelope(ValuePacket {
            root: 0,
            nodes: vec![PortableValueNode::Sequence(vec![0])],
        })
        .expect("into_envelope defers packet traversal");
    assert!(matches!(
        cyclic_env.validate(),
        Err(PortableCapabilityError::InvalidPacket(_))
    ));
    assert!(!cyclic_env.value_validated.load(Ordering::Acquire));
    let (_, recovered_claims) = cyclic_env.recover();
    for c in recovered_claims {
        c.release().await.expect("release cyclic claim");
    }
    h.dispose().await.expect("dispose fiber");
}

// ============================================================================
// 4. Concurrency, SplitMix64 & 1,024-Waiter Probes
// ============================================================================

fn assert_send_waiter_queue_thousand_cancels_fifo() {
    let mut queue = SendWaiterQueue::new();
    let mut live = Vec::with_capacity(1024);
    for waiter_id in 0..1024_u64 {
        queue.push_back(waiter_id).expect("push waiter");
        live.push(waiter_id);
    }
    assert_eq!(queue.front(), Some(0));
    let mut rng = SplitMix64::new(0x5E4D_1024_F1F0_CA4C);
    for _ in 0..512 {
        let idx = rng.next_range(live.len());
        let cancelled = live.remove(idx);
        assert!(queue.remove(cancelled), "cancelled waiter must exist");
        assert!(
            !queue.remove(cancelled),
            "duplicate remove must return false"
        );
    }
    for extra in 1024..1152_u64 {
        queue.push_back(extra).expect("push post-cancel waiter");
        live.push(extra);
    }
    let mut popped = Vec::with_capacity(live.len());
    while let Some(waiter) = queue.pop_front() {
        popped.push(waiter);
    }
    assert_eq!(popped, live);
    assert_eq!(queue.front(), None);
}

async fn assert_live_stream_cancellation_fifo_and_zero_credit_grant() {
    let root = Context::new();
    let (h, foreign) = spawn_bound_context(&root).await;
    let cap = issue_noop(&foreign, "fifo-stream", 0x77);
    let borrowed = cap.borrow(&foreign).expect("borrow");
    let (tx, mut rx) = borrowed.open_stream(0).expect("open zero-credit stream");
    let tx = Arc::new(tx);
    // Poll each sender once sequentially so arrival order 0..64 in SendWaiterQueue is exact.
    let mut waiters = Vec::with_capacity(64);
    for seq in 0..64_u64 {
        let sender = tx.clone();
        let mut fut = Box::pin(async move { sender.send(u64_packet(seq)).await });
        assert!(futures::poll!(fut.as_mut()).is_pending());
        waiters.push((seq, fut));
    }
    assert_eq!(
        foreign
            .portable_capability_snapshot()
            .expect("snapshot")
            .waiting_senders,
        64
    );
    let mut survivor_futs = Vec::with_capacity(32);
    for (seq, fut) in waiters {
        if seq % 2 == 1 {
            drop(fut);
        } else {
            survivor_futs.push(fut);
        }
    }
    assert_eq!(
        foreign
            .portable_capability_snapshot()
            .expect("snapshot")
            .waiting_senders,
        32
    );
    let survivors: Vec<_> = survivor_futs.into_iter().map(tokio::spawn).collect();
    // Grant all 32 credits at once; racing woken tasks must still commit in exact FIFO order.
    rx.grant(32).expect("grant exact credits for 32 survivors");
    for jh in survivors {
        jh.await.expect("join survivor").expect("send committed");
    }
    for expected_seq in (0..64_u64).step_by(2) {
        let item = rx.recv().await.expect("recv ok").expect("item present");
        assert_eq!(item, u64_packet(expected_seq));
    }
    let snap = foreign.portable_capability_snapshot().expect("snapshot");
    assert_eq!(snap.waiting_senders, 0);
    assert_eq!(snap.stream_credits, 0);
    assert_eq!(snap.stream_items, 0);
    drop(tx);
    rx.close().await.expect("close stream");
    drop(borrowed);
    cap.release().await.expect("release cap");
    h.dispose().await.expect("dispose");
}

async fn run_splitmix64_ledger_conservation_probe() {
    let root = Context::new();
    let (h, foreign) = spawn_bound_context(&root).await;
    let mut rng = SplitMix64::new(0x1ED6_E4C0_45E4_7701);
    let mut owned_pool: Vec<PortableCapabilityOwned> = Vec::new();
    let mut streams: Vec<(PortableStreamSender, PortableStreamReceiver, usize, usize)> = Vec::new();
    let mut model_resources = 0_usize;
    let mut model_streams = 0_usize;
    let mut model_credits = 0_usize;
    let mut model_items = 0_usize;
    for step in 0..140 {
        match rng.next_range(6) {
            0 if owned_pool.len() < 12 => {
                owned_pool.push(issue_noop(&foreign, "model-cap", (step % 251 + 1) as u8));
                model_resources += 1;
            }
            1 if !owned_pool.is_empty() => {
                let idx = rng.next_range(owned_pool.len());
                let staged = owned_pool.swap_remove(idx).stage_call_transfer();
                let (_, recovered) = staged.rollback();
                owned_pool.push(recovered);
            }
            2 if !owned_pool.is_empty() && streams.len() < 8 => {
                let idx = rng.next_range(owned_pool.len());
                let borrowed = owned_pool[idx].borrow(&foreign).expect("borrow for stream");
                let init_credit = rng.next_range(4);
                let (tx, rx) = borrowed.open_stream(init_credit).expect("open stream");
                streams.push((tx, rx, init_credit, 0));
                model_streams += 1;
                model_credits += init_credit;
            }
            3 if !streams.is_empty() => {
                let idx = rng.next_range(streams.len());
                let grant = rng.next_range(3) + 1;
                streams[idx].1.grant(grant).expect("grant credits");
                streams[idx].2 += grant;
                model_credits += grant;
            }
            4 if !streams.is_empty() => {
                let idx = rng.next_range(streams.len());
                if streams[idx].2 > 0 {
                    streams[idx]
                        .0
                        .send(u64_packet(step as u64))
                        .await
                        .expect("send with positive credit");
                    streams[idx].2 -= 1;
                    streams[idx].3 += 1;
                    model_credits -= 1;
                    model_items += 1;
                } else if streams[idx].3 > 0 {
                    let item = streams[idx]
                        .1
                        .recv()
                        .await
                        .expect("recv ok")
                        .expect("queued item");
                    assert!(matches!(item.nodes[0], PortableValueNode::Unsigned(_)));
                    streams[idx].3 -= 1;
                    model_items -= 1;
                }
            }
            _ => {
                if !streams.is_empty() && rng.next_range(2) == 0 {
                    let idx = rng.next_range(streams.len());
                    let (tx, rx, rem_credits, rem_items) = streams.swap_remove(idx);
                    drop(tx);
                    rx.close().await.expect("close stream");
                    model_streams -= 1;
                    model_credits -= rem_credits;
                    model_items -= rem_items;
                } else if !owned_pool.is_empty() && streams.is_empty() {
                    let idx = rng.next_range(owned_pool.len());
                    owned_pool
                        .swap_remove(idx)
                        .release()
                        .await
                        .expect("release capability");
                    model_resources -= 1;
                }
            }
        }
        let snap = foreign
            .portable_capability_snapshot()
            .expect("ledger snapshot");
        assert_eq!(
            snap.resources, model_resources,
            "step {step}: resources drift"
        );
        assert_eq!(snap.operations, 0, "step {step}: leaked operation");
        assert_eq!(snap.streams, model_streams, "step {step}: streams drift");
        assert_eq!(
            snap.stream_credits, model_credits,
            "step {step}: credits drift"
        );
        assert_eq!(snap.stream_items, model_items, "step {step}: items drift");
    }
    for (tx, rx, _, _) in streams {
        drop(tx);
        rx.close().await.expect("final stream close");
    }
    for cap in owned_pool {
        cap.release().await.expect("final cap release");
    }
    let final_snap = foreign
        .portable_capability_snapshot()
        .expect("final snapshot");
    assert_eq!(
        final_snap,
        PortableCapabilitySnapshot {
            resources: 0,
            operations: 0,
            streams: 0,
            stream_items: 0,
            stream_credits: 0,
            waiting_senders: 0,
            waiting_receivers: 0,
        }
    );
    h.dispose().await.expect("dispose");
}
