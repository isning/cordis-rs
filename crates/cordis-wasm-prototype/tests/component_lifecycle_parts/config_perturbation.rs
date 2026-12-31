//! 4-section 1:1 field perturbation suite for `WasmPluginConfig` (all 7 fields)
//! and multi-error `WasmInstance::close` teardown folding.

#[path = "../../../../tests/support/harness.rs"]
mod harness;

use super::{RUST, config, context_donor, support};
use crate::harness::cordis_test;
use cordis_core::{Context, Plugin as _};
use cordis_executor::{ForeignInstance, PluginExecutor};
use cordis_wasm_prototype::{
    FailureKind, ValueNode, ValuePacket, WasmEngine, WasmExecutor, WasmGenerationControlPort,
    WasmOperationContracts, WasmPluginConfig, WasmResourceSnapshot,
};
use std::sync::Arc;

// 1. Case Schema & Runner
struct WasmPluginConfigPerturbationCase {
    name: &'static str,
    mutate: fn(&mut WasmPluginConfig),
    expect_prepare_ok: bool,
    expected_kind: Option<FailureKind>,
    expected_substr: &'static str,
}

// 2 & 3. Functional & Negative 1:1 Perturbation Table Across All 7 Fields
const CONFIG_PERTURBATION_CASES: &[WasmPluginConfigPerturbationCase] = &[
    WasmPluginConfigPerturbationCase {
        name: "baseline_rust_fixture_config_prepares_cleanly",
        mutate: |_| {},
        expect_prepare_ok: true,
        expected_kind: None,
        expected_substr: "",
    },
    WasmPluginConfigPerturbationCase {
        name: "field_1_bytes_corrupted_magic_rejected",
        mutate: |cfg| {
            cfg.bytes = Arc::from(&b"not-a-wasm-component"[..]);
        },
        expect_prepare_ok: false,
        expected_kind: Some(FailureKind::Abi),
        expected_substr: "",
    },
    WasmPluginConfigPerturbationCase {
        name: "field_2_plugin_id_empty_rejected",
        mutate: |cfg| {
            cfg.plugin_id.clear();
        },
        expect_prepare_ok: false,
        expected_kind: Some(FailureKind::Abi),
        expected_substr: "plugin id is empty",
    },
    WasmPluginConfigPerturbationCase {
        name: "field_3_world_coordinate_mismatch_rejected",
        mutate: |cfg| {
            cfg.world = "cordis:plugin/plugin@9.9.9".into();
        },
        expect_prepare_ok: false,
        expected_kind: Some(FailureKind::Abi),
        expected_substr: "world mismatch",
    },
    WasmPluginConfigPerturbationCase {
        name: "field_4_value_schema_mismatch_rejected",
        mutate: |cfg| {
            cfg.value_schema = "cordis:value-packet@9.9.9".into();
        },
        expect_prepare_ok: false,
        expected_kind: Some(FailureKind::Abi),
        expected_substr: "value schema mismatch",
    },
    WasmPluginConfigPerturbationCase {
        name: "field_5_operations_duplicate_effect_id_rejected",
        mutate: |cfg| {
            cfg.operations = WasmOperationContracts {
                services: Vec::new(),
                events: Vec::new(),
                effects: vec![7, 7],
            };
        },
        expect_prepare_ok: false,
        expected_kind: Some(FailureKind::Abi),
        expected_substr: "duplicate effect contract 7",
    },
    WasmPluginConfigPerturbationCase {
        name: "field_6_initial_config_case_value_out_of_range_rejected",
        mutate: |cfg| {
            cfg.initial_config = ValuePacket {
                root: 0,
                nodes: vec![ValueNode::CaseValue(("broken".into(), 99))],
                resources: Vec::new(),
            };
        },
        expect_prepare_ok: false,
        expected_kind: Some(FailureKind::Abi),
        expected_substr: "packet reference is out of range",
    },
    WasmPluginConfigPerturbationCase {
        name: "field_7_control_port_present_prepares_cleanly",
        mutate: |cfg| {
            cfg.control = Some(WasmGenerationControlPort::new());
        },
        expect_prepare_ok: true,
        expected_kind: None,
        expected_substr: "",
    },
];

#[test]
fn wasm_plugin_config_seven_field_prepare_perturbation_table_holds() {
    let executor = WasmExecutor::new().expect("create WasmExecutor");
    for case in CONFIG_PERTURBATION_CASES {
        let mut cfg = config(RUST);
        (case.mutate)(&mut cfg);
        match executor.prepare(cfg) {
            Ok(_) => assert!(
                case.expect_prepare_ok,
                "case `{}` unexpectedly succeeded",
                case.name
            ),
            Err(err) => {
                assert!(
                    !case.expect_prepare_ok,
                    "case `{}` unexpectedly failed: {err}",
                    case.name
                );
                if let Some(kind) = case.expected_kind {
                    assert_eq!(err.kind, kind, "case `{}` kind mismatch", case.name);
                }
                assert!(
                    err.message.contains(case.expected_substr),
                    "case `{}` message `{}` missing `{}`",
                    case.name,
                    err.message,
                    case.expected_substr
                );
            }
        }
    }
}

// 4. Runtime Perturbation: `plugin_id`/`operations` Descriptor Mismatch, `control` Binding & Multi-Disposer Error Folding
cordis_test! {
    async fn wasm_plugin_config_runtime_fields_and_multi_disposer_error_folding_hold() {
        let engine = WasmEngine::new().expect("shared engine");
        let executor = Arc::new(WasmExecutor::from_engine(engine));

        // Perturb `plugin_id` (non-empty mismatch against guest descriptor) -> rejected at instantiate.
        let mut wrong_id = config(RUST);
        wrong_id.plugin_id = "cordis.fixture.other".into();
        let def_wrong_id = executor.prepare(wrong_id).unwrap();
        let err_id = match executor.instantiate(def_wrong_id).await {
            Ok(_) => panic!("mismatched plugin_id must fail descriptor validation"),
            Err(err) => err,
        };
        assert_eq!(err_id.kind, FailureKind::Abi);
        assert!(err_id.message.contains("plugin id mismatch"));

        // Perturb `operations` (valid contract set missing declared effect) -> rejected at instantiate.
        let mut wrong_ops = config(RUST);
        wrong_ops.operations = support::fixture_operations("cordis.fixture.rust");
        wrong_ops.operations.effects.pop();
        let def_wrong_ops = executor.prepare(wrong_ops).unwrap();
        let err_ops = match executor.instantiate(def_wrong_ops).await {
            Ok(_) => panic!("mismatched operations must fail descriptor comparison"),
            Err(err) => err,
        };
        assert_eq!(err_ops.kind, FailureKind::Abi);
        assert!(err_ops.message.contains("effect contract identity mismatch"));

        // Perturb `control`: `None` vs `Some(port)` binds live generation control and folds multiple disposer errors on close.
        let port = WasmGenerationControlPort::new();
        assert!(port.current().is_none());
        let mut controlled = config(RUST);
        controlled.control = Some(port.clone());
        controlled.initial_config = ValuePacket {
            root: 0,
            nodes: vec![ValueNode::Text("disposer-error".into())],
            resources: Vec::new(),
        };

        let root = Context::new();
        let capture = Arc::default();
        let donor = root.spawn(context_donor(Arc::clone(&capture))).await.unwrap();
        let foreign = capture.context.lock().take().unwrap();

        let def_ctrl = executor.prepare(controlled).unwrap();
        let mut instance = executor.instantiate(def_ctrl).await.unwrap();
        assert!(
            port.current().is_some(),
            "control=Some(port) must bind live generation handle during instantiate"
        );
        instance.activate(foreign).await.unwrap();
        donor.dispose().await.unwrap();

        let close_err = instance
            .close()
            .await
            .expect_err("disposer-error command must surface aggregated close error");
        assert_eq!(close_err.kind, FailureKind::Guest);
        assert!(
            close_err.message.contains("; Guest:"),
            "close() must fold both failing disposers into diagnostic, got: {}",
            close_err.message
        );
        assert!(
            port.current().is_none(),
            "control port must clear once Store drops"
        );
        assert_eq!(executor.observer().resources(), WasmResourceSnapshot::default());
    }
}
