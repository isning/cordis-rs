//! Application-facade canonical export surface and wire-vocabulary verification.

use cordis::{
    BoxError, ConfigurableService, Context, Event, FiberHandle, FiberId, FiberState, InjectSpec,
    Level, Logger, Plugin, PreparedChange, PreparedPlugin, QueryOutcome, RootConfig, Routing,
    Scope, Service, ServiceRealm, UpdateOutcome, effect, event, lifecycle, logger, observation,
    plugin, service,
};
use std::convert::Infallible;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// 1. Runner & Rig
// ---------------------------------------------------------------------------

struct Ping;
impl Event for Ping {
    const NAME: &'static str = "facade-smoke-ping";
    type Args = u32;
    type Output = u32;
}

struct NeverPlugin;
impl Plugin for NeverPlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Self::PrepareError> {
        Ok(())
    }

    async fn apply(&self, _: Context, _: &()) -> Result<(), Self::ApplyError> {
        Ok(())
    }
}

struct FacadeService;
impl Service for FacadeService {
    const NAME: &'static str = "facade-service";
}

impl ConfigurableService for FacadeService {
    type Config = u8;
    type Layer = u8;
    type Resolved = u8;
    type PrepareError = Infallible;
    type ComposeError = Infallible;

    fn prepare_config(config: Self::Config) -> Result<Self::Layer, Self::PrepareError> {
        Ok(config)
    }

    fn compose_config<'a>(
        base: Option<&'a Self::Layer>,
        layers: impl IntoIterator<Item = &'a Self::Layer>,
        head: Option<&'a Self::Layer>,
    ) -> Result<Self::Resolved, Self::ComposeError> {
        Ok(base.copied().unwrap_or(0)
            + layers.into_iter().copied().sum::<u8>()
            + head.copied().unwrap_or(0))
    }
}

struct SurfaceTypeCase {
    label: &'static str,
    type_name: &'static str,
}

fn assert_all_ok(label: &str, failures: Vec<String>) {
    assert!(
        failures.is_empty(),
        "{label} failed ({} case(s)):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

// ---------------------------------------------------------------------------
// 2. Positive & Single-Field Perturbation Table
// ---------------------------------------------------------------------------

#[test]
fn application_facade_exports_documented_root_and_explicit_whitelist_submodules() {
    let cases = [
        SurfaceTypeCase {
            label: "root_box_error",
            type_name: std::any::type_name::<BoxError>(),
        },
        SurfaceTypeCase {
            label: "root_root_config",
            type_name: std::any::type_name::<RootConfig>(),
        },
        SurfaceTypeCase {
            label: "root_fiber_handle",
            type_name: std::any::type_name::<FiberHandle>(),
        },
        SurfaceTypeCase {
            label: "root_fiber_id",
            type_name: std::any::type_name::<FiberId>(),
        },
        SurfaceTypeCase {
            label: "root_fiber_state",
            type_name: std::any::type_name::<FiberState>(),
        },
        SurfaceTypeCase {
            label: "root_inject_spec",
            type_name: std::any::type_name::<InjectSpec>(),
        },
        SurfaceTypeCase {
            label: "root_level",
            type_name: std::any::type_name::<Level>(),
        },
        SurfaceTypeCase {
            label: "root_logger",
            type_name: std::any::type_name::<Logger>(),
        },
        SurfaceTypeCase {
            label: "root_prepared_change",
            type_name: std::any::type_name::<PreparedChange>(),
        },
        SurfaceTypeCase {
            label: "root_query_outcome",
            type_name: std::any::type_name::<QueryOutcome<u32>>(),
        },
        SurfaceTypeCase {
            label: "root_scope",
            type_name: std::any::type_name::<Scope>(),
        },
        SurfaceTypeCase {
            label: "root_service_realm",
            type_name: std::any::type_name::<ServiceRealm>(),
        },
        SurfaceTypeCase {
            label: "root_update_outcome",
            type_name: std::any::type_name::<UpdateOutcome>(),
        },
        SurfaceTypeCase {
            label: "effect_cleanup_receipt",
            type_name: std::any::type_name::<effect::EffectCleanupReceipt>(),
        },
        SurfaceTypeCase {
            label: "effect_failure",
            type_name: std::any::type_name::<effect::EffectFailure>(),
        },
        SurfaceTypeCase {
            label: "effect_failure_kind",
            type_name: std::any::type_name::<effect::EffectFailureKind>(),
        },
        SurfaceTypeCase {
            label: "effect_registration",
            type_name: std::any::type_name::<effect::EffectRegistration>(),
        },
        SurfaceTypeCase {
            label: "effect_registration_error",
            type_name: std::any::type_name::<effect::EffectRegistrationError>(),
        },
        SurfaceTypeCase {
            label: "effect_task_registration_error",
            type_name: std::any::type_name::<effect::TaskRegistrationError>(),
        },
        SurfaceTypeCase {
            label: "event_dispatch_error",
            type_name: std::any::type_name::<event::DispatchError>(),
        },
        SurfaceTypeCase {
            label: "event_dispatch_error_kind",
            type_name: std::any::type_name::<event::DispatchErrorKind>(),
        },
        SurfaceTypeCase {
            label: "event_reg_error",
            type_name: std::any::type_name::<event::ListenerRegistrationError>(),
        },
        SurfaceTypeCase {
            label: "event_reg_error_kind",
            type_name: std::any::type_name::<event::ListenerRegistrationErrorKind>(),
        },
        SurfaceTypeCase {
            label: "event_wire_codec_id",
            type_name: std::any::type_name::<event::WireCodecId>(),
        },
        SurfaceTypeCase {
            label: "event_wire_codec_mask",
            type_name: std::any::type_name::<event::WireCodecMask>(),
        },
        SurfaceTypeCase {
            label: "event_invalid_wire_codec_id",
            type_name: std::any::type_name::<event::InvalidWireCodecId>(),
        },
        SurfaceTypeCase {
            label: "event_wire_bytes",
            type_name: std::any::type_name::<event::WireBytes>(),
        },
        SurfaceTypeCase {
            label: "event_wire_event",
            type_name: std::any::type_name::<event::WireEvent>(),
        },
        SurfaceTypeCase {
            label: "event_wire_transcoder",
            type_name: std::any::type_name::<event::WireTranscoder<u32, u32>>(),
        },
        SurfaceTypeCase {
            label: "event_opaque_wire_payload",
            type_name: std::any::type_name::<event::OpaqueWirePayload>(),
        },
        SurfaceTypeCase {
            label: "plugin_inject_spec",
            type_name: std::any::type_name::<plugin::InjectSpec>(),
        },
        SurfaceTypeCase {
            label: "plugin_prepared_change",
            type_name: std::any::type_name::<plugin::PreparedChange>(),
        },
        SurfaceTypeCase {
            label: "plugin_prepared_plugin",
            type_name: std::any::type_name::<plugin::PreparedPlugin>(),
        },
        SurfaceTypeCase {
            label: "lifecycle_spawn_error",
            type_name: std::any::type_name::<lifecycle::SpawnError>(),
        },
        SurfaceTypeCase {
            label: "logger_record",
            type_name: std::any::type_name::<logger::LogRecord>(),
        },
        SurfaceTypeCase {
            label: "observation_snapshot",
            type_name: std::any::type_name::<observation::RuntimeSnapshot>(),
        },
        SurfaceTypeCase {
            label: "service_lookup_error",
            type_name: std::any::type_name::<service::ServiceLookupError>(),
        },
    ];

    let mut failures = Vec::new();
    for case in cases {
        if case.type_name.is_empty() {
            failures.push(format!("{}: empty type_name", case.label));
        }
    }
    assert_all_ok("FACADE_SURFACE_CASES", failures);

    let root = Context::new();
    let _same_root = root.root();
    let _pub = root.provide(Arc::new(FacadeService)).unwrap();
    assert_eq!(
        root.resolve_config::<FacadeService>(Some(&2), Some(&3))
            .unwrap(),
        5
    );
    let _reg = root
        .on::<Ping, _>(event::observer_sync(|_, _: u32| Ok::<_, Infallible>(())))
        .unwrap();
    assert_eq!(
        root.wire_codec_mask::<Ping>(&Routing::Unscoped),
        event::WireCodecMask::ALL
    );

    fn pin_cleanup_bound<R: effect::CleanupResult>() {}
    pin_cleanup_bound::<Result<(), Infallible>>();
    fn pin_plugin_bound<P: Plugin + plugin::Plugin>() {}
    pin_plugin_bound::<NeverPlugin>();
}

// ---------------------------------------------------------------------------
// 3. Boundary & Fail-Closed Codec Re-Export Table
// ---------------------------------------------------------------------------

#[test]
fn facade_wire_codec_reexports_preserve_fail_closed_single_bit_contract() {
    assert!(event::WireCodecId::from_bit(0).is_err());
    assert!(event::WireCodecId::from_bit(0b0011).is_err());
    let c1 = event::WireCodecId::from_bit(0b0010).unwrap();
    let mask = event::WireCodecMask::from_id(c1);
    assert!(mask.contains(c1));
    assert_eq!(mask.as_single(), Some(c1));
}

// ---------------------------------------------------------------------------
// 4. Typed Plugin Factory & Wire Transcoder Construction
// ---------------------------------------------------------------------------

#[test]
fn native_plugin_factory_and_wire_transcoder_operate_through_facade_imports() {
    struct NativePlugin(String);
    struct NativeInput(usize);

    impl Plugin for NativePlugin {
        type Config = u8;
        type Input = NativeInput;
        type PrepareError = Infallible;
        type ApplyError = Infallible;

        fn prepare(&self, config: u8) -> Result<NativeInput, Self::PrepareError> {
            Ok(NativeInput(self.0.len() + usize::from(config)))
        }

        async fn apply(&self, _: Context, _: &NativeInput) -> Result<(), Self::ApplyError> {
            Ok(())
        }
    }

    let resolve: fn(String) -> NativePlugin = NativePlugin;
    let plugin = resolve("native".into());
    let input: NativeInput = plugin.prepare(7).unwrap();
    assert_eq!(input.0, 13);
    let _: PreparedPlugin = PreparedPlugin::from_input(plugin, input);

    let codec = event::WireCodecId::from_bit(0x01).unwrap();
    let _transcoder: event::WireTranscoder<u32, u32> = event::WireTranscoder::new(
        move |v: &u32| {
            Ok::<_, Infallible>(event::OpaqueWirePayload {
                codec,
                bytes: event::WireBytes::Shared(Arc::from(v.to_le_bytes().as_slice())),
                origin_tag: None,
            })
        },
        |_p| Ok::<_, Infallible>(0u32),
        move |v: &u32| {
            Ok::<_, Infallible>(event::OpaqueWirePayload {
                codec,
                bytes: event::WireBytes::Shared(Arc::from(v.to_le_bytes().as_slice())),
                origin_tag: None,
            })
        },
        |_p| Ok::<_, Infallible>(0u32),
    );
}
