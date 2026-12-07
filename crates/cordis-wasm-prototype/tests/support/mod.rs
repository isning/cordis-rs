use cordis_wasm_prototype::{
    EventDeclaration, PortableContract, ServiceDeclaration, WasmOperationContracts,
};

fn contract(interface_name: &str) -> PortableContract {
    PortableContract {
        namespace: "cordis.fixture".into(),
        package_name: "lifecycle".into(),
        interface_name: interface_name.into(),
        exact_version: "1.0.0".into(),
        schema_sha256: "4f6f92944c1cb61edca34bfdd74e7d30a6690decd44532c95a0ebc04355f1ca2".into(),
    }
}

pub fn fixture_operations(plugin_id: &str) -> WasmOperationContracts {
    match plugin_id {
        "cordis.fixture.rust" => WasmOperationContracts {
            services: vec![
                ServiceDeclaration {
                    id: 10,
                    name: "cordis.wasm.input".into(),
                    contract: contract("input"),
                },
                ServiceDeclaration {
                    id: 11,
                    name: "cordis.wasm.output".into(),
                    contract: contract("output"),
                },
            ],
            events: vec![
                EventDeclaration {
                    id: 20,
                    name: "cordis.wasm.query".into(),
                    args: contract("query-args"),
                    output: contract("query-output"),
                },
                EventDeclaration {
                    id: 21,
                    name: "cordis.wasm.flow".into(),
                    args: contract("flow-args"),
                    output: contract("flow-output"),
                },
            ],
            effects: vec![7, 8],
        },
        "cordis.fixture.c" => WasmOperationContracts {
            services: Vec::new(),
            events: Vec::new(),
            effects: vec![7, 8],
        },
        "cordis.fixture.wasi" | "cordis.fixture.invalid" => WasmOperationContracts {
            services: Vec::new(),
            events: Vec::new(),
            effects: Vec::new(),
        },
        other => panic!("unknown fixture operation profile {other}"),
    }
}
