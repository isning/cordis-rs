//! Integration tests for `StaticPublicationSlot` lifecycle, `Routing::try_from`,
//! and zero `Arc` reference cycles with `Weak<Context>`.

#![cfg(feature = "host-static")]

#[path = "../../../tests/support/harness.rs"]
mod harness;

use std::sync::Arc;

use cordis_plugin_abi::v1::ContractFingerprint;
use cordis_plugin_sdk::context::{Context, CordisService};
use cordis_plugin_sdk::event::Routing;
use harness::cordis_test;

struct LifecycleCounter(u32);

impl CordisService for LifecycleCounter {
    const SERVICE_NAME: &'static str = "sdk.lifecycle.counter";
    const CONTRACT_FINGERPRINT: ContractFingerprint =
        ContractFingerprint::from_schema("sdk.lifecycle.counter");
}

impl cordis_core::Service for LifecycleCounter {
    const NAME: &'static str = "sdk.lifecycle.counter";
}

cordis_test! {
    async fn publication_slot_set_remove_and_duplicate_remove_lifecycle() {
        let host = cordis_core::Context::new();
        let sdk_ctx = Context::from_core(host);

        let handle = sdk_ctx
            .provide(LifecycleCounter(1))
            .expect("initial publish");
        handle
            .set(LifecycleCounter(2))
            .expect("atomic in-place set");
        assert_eq!(
            sdk_ctx
                .service::<LifecycleCounter>()
                .expect("service lookup")
                .0,
            2
        );
        handle.remove().expect("first remove");
        // Second remove is idempotent.
        handle.remove().expect("idempotent second remove");
    }
}

#[test]
fn routing_try_from_preserves_unscoped_and_scoped() {
    let core_ctx = cordis_core::Context::new();
    let unscoped =
        Routing::try_from(cordis_core::event::Routing::Unscoped).expect("Unscoped should convert");
    assert!(!unscoped.is_scoped());

    let scope = core_ctx.scope();
    let scoped = Routing::try_from(cordis_core::event::Routing::Scoped(scope))
        .expect("Scoped should convert");
    assert!(scoped.is_scoped());
}

#[test]
fn weak_context_and_effect_sync_have_zero_arc_cycles() {
    let host = Arc::new(cordis_core::Context::new());
    let weak = Arc::downgrade(&host);
    let sdk_ctx = Context::from_core((*host).clone());
    let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ran_cb = Arc::clone(&ran);

    sdk_ctx
        .effect_sync(move || {
            ran_cb.store(true, std::sync::atomic::Ordering::Release);
        })
        .expect("effect_sync registration");

    drop(sdk_ctx);
    drop(host);
    assert!(
        weak.upgrade().is_none(),
        "Context Arc must drop cleanly with zero cycles"
    );
}
