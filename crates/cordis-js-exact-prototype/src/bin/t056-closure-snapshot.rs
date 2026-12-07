//! Emit the exact prepared T056 manifest/module/host-source byte closure.

use cordis_js_exact_prototype::{HostExternal, PackageInput, PreparedPackageGraph};
use deno_core::ModuleSpecifier;
use std::{io::Write, path::PathBuf};

fn main() -> anyhow::Result<()> {
    let root = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or_else(|| anyhow::anyhow!("missing pinned DSH root"))?,
    );
    let packages = [
        ("web/web-fetch-http", "web-fetch-http"),
        ("../vendor/schemastery", "schemastery"),
        ("web/web", "web"),
        ("util/timeout", "timeout"),
        ("../vendor/cosmokit", "cosmokit"),
        ("typert/protocol", "typert-protocol"),
        ("llm/llm", "llm"),
        ("../vendor/cordis", "cordis"),
        ("util/values", "values"),
        ("util/crypto", "crypto"),
        ("util/brand", "brand"),
    ];
    let inputs = packages.map(|(relative, identity)| {
        PackageInput::new(
            root.join("packages").join(relative),
            ModuleSpecifier::parse(&format!("cordis-package://dsh-{identity}/"))
                .expect("stable URL"),
        )
    });
    let graph = PreparedPackageGraph::prepare(
        "@deepseek-ai/dsh-web-fetch-http",
        inputs,
        [
            (
                "undici".to_owned(),
                HostExternal::Source(
                    include_bytes!("../../fixtures/t056/undici-host.mjs")
                        .as_slice()
                        .into(),
                ),
            ),
            (
                "node:module".to_owned(),
                HostExternal::Module(ModuleSpecifier::parse("node:module")?),
            ),
        ],
    )?;
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    for (name, bytes) in graph.evidence_files() {
        writeln!(output, "{} {}", name.len(), bytes.len())?;
        output.write_all(name.as_bytes())?;
        output.write_all(&bytes)?;
    }
    Ok(())
}
