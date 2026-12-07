//! Emit the historical T058 closure for byte comparison across an official DSH rebuild.
#[path = "../../tests/support/t058_adapters.rs"]
mod t058_adapters;
use cordis_js_exact_prototype::{HostExternal, PackageInput, PreparedPackageGraph};
use deno_core::ModuleSpecifier;
use std::{io::Write, path::PathBuf, sync::Arc};
use t058_adapters::{
    dsh_node_crypto_t058_adapter, dsh_node_fs_promises_adapter, dsh_node_path_t058_adapter,
};

fn main() -> anyhow::Result<()> {
    let upstream = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or_else(|| anyhow::anyhow!("missing pinned DSH root"))?,
    );
    let caller = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/dsh/t058-caller");
    let packages = [
        PackageInput::new(
            caller,
            ModuleSpecifier::parse("cordis-package://t058-caller/").unwrap(),
        ),
        PackageInput::new(
            upstream.join("packages/util/atomic-write"),
            ModuleSpecifier::parse("cordis-package://t058-atomic-write/").unwrap(),
        ),
    ];
    let externals = [
        (
            "node:fs/promises".to_owned(),
            dsh_node_fs_promises_adapter(),
        ),
        ("node:path".to_owned(), dsh_node_path_t058_adapter()),
        ("node:crypto".to_owned(), dsh_node_crypto_t058_adapter()),
        (
            "node:timers/promises".to_owned(),
            HostExternal::Source(Arc::from(
                "export function setTimeout(ms,value){return new Promise(r=>globalThis.setTimeout(()=>r(value),ms))}"
                    .as_bytes(),
            )),
        ),
    ];
    let graph = PreparedPackageGraph::prepare("t058-caller", packages, externals)?;
    let mut output = std::io::stdout().lock();
    for (name, bytes) in graph.evidence_files() {
        writeln!(output, "{} {}", name.len(), bytes.len())?;
        output.write_all(name.as_bytes())?;
        output.write_all(&bytes)?;
    }
    Ok(())
}
