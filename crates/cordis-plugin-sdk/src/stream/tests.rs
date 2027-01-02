#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
mod native_queue_tests {
    use std::collections::VecDeque;
    use std::future::Future;
    use std::num::NonZeroU32;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use cordis_plugin_abi::v1::{AbiStatusCode, MAX_STREAM_CREDIT};

    use crate::stream::NativeBoundedQueue;

    struct CreditStepCase {
        initial: u32,
        grant: u32,
        expect_ok: bool,
        expected_status: Option<AbiStatusCode>,
    }

    #[test]
    fn credit_step_table_enforces_max_stream_credit_checked_add() {
        let cases = [
            CreditStepCase {
                initial: 1,
                grant: 10,
                expect_ok: true,
                expected_status: None,
            },
            CreditStepCase {
                initial: MAX_STREAM_CREDIT,
                grant: 1,
                expect_ok: false,
                expected_status: Some(AbiStatusCode::QuotaExceeded),
            },
            CreditStepCase {
                initial: MAX_STREAM_CREDIT - 5,
                grant: 5,
                expect_ok: true,
                expected_status: None,
            },
            CreditStepCase {
                initial: MAX_STREAM_CREDIT - 5,
                grant: 6,
                expect_ok: false,
                expected_status: Some(AbiStatusCode::QuotaExceeded),
            },
            CreditStepCase {
                initial: 16,
                grant: u32::MAX,
                expect_ok: false,
                expected_status: Some(AbiStatusCode::QuotaExceeded),
            },
        ];

        for (idx, case) in cases.iter().enumerate() {
            let q = NativeBoundedQueue::<u32>::new(NonZeroU32::new(case.initial).unwrap());
            let res = q.grant(NonZeroU32::new(case.grant).unwrap());
            assert_eq!(res.is_ok(), case.expect_ok, "case {idx} ok mismatch");
            if let Some(status) = case.expected_status {
                assert_eq!(res.unwrap_err().status_code(), status, "case {idx} status");
            }
        }
    }

    fn poll_ready<F: Future>(fut: F) -> F::Output {
        let mut pinned = pin!(fut);
        let mut cx = Context::from_waker(Waker::noop());
        match pinned.as_mut().poll(&mut cx) {
            Poll::Ready(val) => val,
            Poll::Pending => panic!("expected immediate Poll::Ready with available stream credit"),
        }
    }

    #[test]
    fn sender_finished_allows_receiver_to_drain_buffered_items_before_eof() {
        poll_ready(async {
            let q = NativeBoundedQueue::new(NonZeroU32::new(4).unwrap());
            q.send(10_u32).await.unwrap();
            q.send(20_u32).await.unwrap();
            q.finish_sender();

            // Subsequent sends fail after sender_finished.
            let err = q.send(30_u32).await.unwrap_err();
            assert_eq!(err.status_code(), AbiStatusCode::Cancelled);

            // Buffered items still drain cleanly in FIFO order before Ok(None) EOF.
            assert_eq!(q.recv().await.unwrap(), Some(10));
            assert_eq!(q.recv().await.unwrap(), Some(20));
            assert_eq!(q.recv().await.unwrap(), None);
        });
    }

    struct SplitMix64(u64);

    impl SplitMix64 {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
    }

    #[test]
    fn splitmix64_model_check_matches_vecdeque_fifo() {
        poll_ready(async {
            let q = NativeBoundedQueue::new(NonZeroU32::new(16).unwrap());
            let mut model = VecDeque::new();
            let mut rng = SplitMix64(0x5eed_cafe_1234_5678);
            let mut next_val = 1_u64;

            for _ in 0..256 {
                let op = rng.next() % 3;
                if (op < 2 && model.len() < 16) || model.is_empty() {
                    q.send(next_val).await.unwrap();
                    model.push_back(next_val);
                    next_val += 1;
                } else {
                    let got = q.recv().await.unwrap();
                    assert_eq!(got, model.pop_front());
                    q.grant(NonZeroU32::new(1).unwrap()).unwrap();
                }
            }

            q.finish_sender();
            while let Some(expected) = model.pop_front() {
                assert_eq!(q.recv().await.unwrap(), Some(expected));
            }
            assert_eq!(q.recv().await.unwrap(), None);
        });
    }

    #[test]
    fn finish_sender_wakes_parked_sender_when_credit_is_exhausted() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::task::Wake;

        struct FlagWaker(AtomicBool);
        impl Wake for FlagWaker {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let q = NativeBoundedQueue::new(NonZeroU32::new(1).unwrap());
        poll_ready(q.send(1_u32)).expect("consume initial credit");

        let mut blocked_send = Box::pin(q.send(2_u32));
        let flag = Arc::new(FlagWaker(AtomicBool::new(false)));
        let waker = Waker::from(Arc::clone(&flag));
        let mut cx = Context::from_waker(&waker);
        assert!(matches!(blocked_send.as_mut().poll(&mut cx), Poll::Pending));

        q.finish_sender();
        assert!(
            flag.0.load(Ordering::SeqCst),
            "finish_sender must wake parked senders"
        );

        match blocked_send.as_mut().poll(&mut cx) {
            Poll::Ready(Err(err)) => {
                assert_eq!(err.status, AbiStatusCode::Cancelled as u32);
                assert!(
                    err.message.contains("stream sender finished"),
                    "got: {}",
                    err.message
                );
            }
            other => panic!("expected Poll::Ready(Err(Cancelled)), got {other:?}"),
        }
        assert_eq!(poll_ready(q.recv()).unwrap(), Some(1_u32));
        assert_eq!(poll_ready(q.recv()).unwrap(), None);
    }
}
