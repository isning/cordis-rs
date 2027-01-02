//! Integration tests for 4-state `CallerTlsState` isolation across sync/async
//! local service hops, event dispatch clearing, spawned tasks, and panic unwind.

#[path = "../../../tests/support/harness.rs"]
mod harness;

use std::panic::{AssertUnwindSafe, catch_unwind};

use cordis_plugin_sdk::context::caller_tls::{
    CallerTlsState, HostCallerAuthority, current_caller_tls_state, enter_local_service_hop_async,
    enter_local_service_hop_sync, with_caller_tls_state,
};
use harness::cordis_test;

#[test]
fn caller_tls_state_transitions_and_panic_unwind_restore() {
    assert_eq!(current_caller_tls_state(), CallerTlsState::Inherited);

    let auth_a = HostCallerAuthority::new(101, 1);
    let auth_b = HostCallerAuthority::new(202, 2);

    with_caller_tls_state(CallerTlsState::Outbound(auth_a), || {
        assert_eq!(current_caller_tls_state(), CallerTlsState::Outbound(auth_a));
        // Outbound -> Inbound on local service hop.
        enter_local_service_hop_sync(|| {
            assert_eq!(current_caller_tls_state(), CallerTlsState::Inbound(auth_a));
            // Panic unwind restores outer state.
            let panicked = catch_unwind(AssertUnwindSafe(|| {
                with_caller_tls_state(CallerTlsState::Outbound(auth_b), || {
                    panic!("simulated callee panic");
                });
            }));
            assert!(panicked.is_err());
            assert_eq!(current_caller_tls_state(), CallerTlsState::Inbound(auth_a));
        });
        assert_eq!(current_caller_tls_state(), CallerTlsState::Outbound(auth_a));
    });

    assert_eq!(current_caller_tls_state(), CallerTlsState::Inherited);
}

struct CallerHopTopologyCase {
    name: &'static str,
    outer: CallerTlsState,
    explicit_hop: Option<CallerTlsState>,
    expected_inside: CallerTlsState,
}

cordis_test! {
    async fn caller_hop_topology_table() {
        let auth_a = HostCallerAuthority::new(1, 10);
        let auth_b = HostCallerAuthority::new(2, 20);
        let auth_c = HostCallerAuthority::new(3, 30);

        let cases = [
            CallerHopTopologyCase {
                name: "A->B promotes Outbound to Inbound",
                outer: CallerTlsState::Outbound(auth_a),
                explicit_hop: None,
                expected_inside: CallerTlsState::Inbound(auth_a),
            },
            CallerHopTopologyCase {
                name: "A->B->C preserves explicit nested hop",
                outer: CallerTlsState::Inbound(auth_b),
                explicit_hop: Some(CallerTlsState::Outbound(auth_c)),
                expected_inside: CallerTlsState::Inbound(auth_c),
            },
            CallerHopTopologyCase {
                name: "A->Event->B stays Cleared",
                outer: CallerTlsState::Outbound(auth_a),
                explicit_hop: Some(CallerTlsState::Cleared),
                expected_inside: CallerTlsState::Cleared,
            },
        ];

        for case in cases {
            let observed = with_caller_tls_state(case.outer, || {
                enter_local_service_hop_async(case.explicit_hop, async {
                    tokio::task::yield_now().await;
                    current_caller_tls_state()
                })
            })
            .await;
            assert_eq!(observed, case.expected_inside, "{}", case.name);

            // Outer ambient state after async hop remains Inherited on this task.
            assert_eq!(current_caller_tls_state(), CallerTlsState::Inherited);

            // Verify spawn_task boundary starts Inherited (no caller leak).
            let outer = case.outer;
            let leaked = with_caller_tls_state(outer, || {
                tokio::spawn(async { current_caller_tls_state() })
            })
            .await
            .expect("spawned task should succeed");
            assert_eq!(leaked, CallerTlsState::Inherited, "{}", case.name);
        }
    }
}

fn assert_send<T: Send>(_: &T) {}

#[test]
fn local_service_hop_future_remains_send_with_thread_bound_restore_guard() {
    let fut = enter_local_service_hop_async(
        Some(CallerTlsState::Outbound(HostCallerAuthority::new(7, 1))),
        std::future::ready(42_u32),
    );
    assert_send(&fut);
}
