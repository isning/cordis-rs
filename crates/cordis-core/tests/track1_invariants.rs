//! Forward invariant tests for Track 1 core stability fixes.

use std::convert::Infallible;
use std::time::Duration;

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin, RootConfig};

struct NoopPlugin;

impl Plugin for NoopPlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, _config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(())
    }

    async fn apply(
        &self,
        _ctx: Context,
        _input: &Self::Input,
    ) -> Result<(), Self::ApplyError> {
        Ok(())
    }
}

#[tokio::test]
async fn root_config_is_publicly_reexported_and_usable() {
    let handle = tokio::runtime::Handle::current();
    let root = Context::with_config(RootConfig::default().with_runtime(handle));
    let fiber = root
        .spawn(PreparedPlugin::from_input(NoopPlugin, ()))
        .await
        .expect("spawn fiber under custom RootConfig");
    assert_eq!(fiber.state(), FiberState::Active);
}

#[cfg(feature = "experimental-foreign")]
#[tokio::test]
async fn effect_group_close_drains_when_owning_root_context_was_dropped_first() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use cordis_core::effect_group::EffectGroupStrategy;

    let cleaned = Arc::new(AtomicUsize::new(0));
    let group = {
        let root = Context::new();
        let group = root
            .experimental_effect_group(EffectGroupStrategy::SequentialLifo)
            .expect("create effect group");
        let cleaned_cb = Arc::clone(&cleaned);
        let _reg = group
            .effect(move || {
                let cleaned_cb = Arc::clone(&cleaned_cb);
                async move {
                    cleaned_cb.fetch_add(1, Ordering::SeqCst);
                    Ok::<(), Infallible>(())
                }
            })
            .expect("register cleanup in group");
        group
    };

    let report = tokio::time::timeout(Duration::from_secs(2), group.close())
        .await
        .expect("EffectGroup::close must not deadlock after root drop");
    assert!(
        report.failures().is_empty(),
        "expected clean drain report: {report:?}"
    );
    assert_eq!(cleaned.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn disposed_fiber_ready_terminates_without_livelock() {
    let root = Context::new();
    let fiber = root
        .spawn(PreparedPlugin::from_input(NoopPlugin, ()))
        .await
        .expect("spawn fiber");
    fiber.dispose().await.expect("dispose fiber");

    let res = tokio::time::timeout(Duration::from_secs(2), fiber.ready())
        .await
        .expect("ready() on disposed fiber must not livelock");
    assert!(res.is_ok(), "ready() resolves cleanly on disposed fiber: {res:?}");
    assert_eq!(fiber.state(), FiberState::Disposed);
}

#[cfg(feature = "experimental-foreign")]
#[tokio::test]
async fn mixed_emit_prevalidates_eligible_wire_codecs_and_contains_encoder_panics() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use cordis_core::codec::{WireCodecId, WireCodecMask};
    use cordis_core::event::{
        DispatchError, Event, ListenerOptions, OpaqueWirePayload, Routing, WireBytes, observer,
    };

    struct MixedEvt;
    impl Event for MixedEvt {
        const NAME: &'static str = "track1.mixed";
        type Args = u32;
        type Output = ();
    }

    let root = Context::new();
    let native_hits = Arc::new(AtomicUsize::new(0));
    let native_hits_cb = Arc::clone(&native_hits);
    let _native_reg = root
        .on_with::<MixedEvt, _>(
            observer(move |_ctx, _arg: u32| {
                let native_hits_cb = Arc::clone(&native_hits_cb);
                async move {
                    native_hits_cb.fetch_add(1, Ordering::SeqCst);
                    Ok::<(), Infallible>(())
                }
            }),
            ListenerOptions::default(),
        )
        .expect("register native listener");

    // Register a WireOnly listener accepting only codec bit 0b0001.
    let _wire_reg = root
        .on_wire_with(
            MixedEvt::NAME,
            WireCodecMask::from_bits(0b0001),
            observer(|_ctx, _payload: OpaqueWirePayload| async move { Ok::<(), Infallible>(()) }),
            ListenerOptions::default(),
        )
        .expect("register wire listener");

    // Emit with mismatched codec bit 0b0010 -> must fail BEFORE native listener runs.
    let bad_codec = WireCodecId::from_bit(0b0010).unwrap();
    let err = root
        .emit_with_wire_codec::<MixedEvt, _, Infallible>(Routing::Unscoped, 42, move |v: &u32| {
            Ok(OpaqueWirePayload {
                codec: bad_codec,
                bytes: WireBytes::Shared(Arc::from(v.to_le_bytes().as_slice())),
                origin_tag: None,
            })
        })
        .await
        .expect_err("mismatched wire codec must fail preflight");
    assert!(matches!(err, DispatchError::WireCodecUnsupported { .. }));
    assert_eq!(
        native_hits.load(Ordering::SeqCst),
        0,
        "native hook must not run before WireOnly codec preflight"
    );

    // Panicking encoder must be contained rather than unwinding caller.
    let err = root
        .emit_with_wire_codec::<MixedEvt, _, Infallible>(
            Routing::Unscoped,
            42,
            |_v: &u32| -> Result<OpaqueWirePayload, Infallible> {
                panic!("encoder boom");
            },
        )
        .await
        .expect_err("panicking encoder must be contained");
    assert!(
        matches!(err, DispatchError::Invocation(_)),
        "expected WireCodecError, got {err:?}"
    );
}
