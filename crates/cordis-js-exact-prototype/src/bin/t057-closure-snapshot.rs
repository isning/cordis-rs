//! Emit the pinned unchanged DSH crypto package byte closure.

use cordis_js_exact_prototype::{PackageInput, PreparedPackageGraph};
use deno_core::ModuleSpecifier;
use std::{io::Write, path::PathBuf};

fn main() -> anyhow::Result<()> {
    let root = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or_else(|| anyhow::anyhow!("missing pinned DSH root"))?,
    );
    let graph = PreparedPackageGraph::prepare(
        "@deepseek-ai/dsh-util-crypto",
        [PackageInput::new(
            root.join("packages/util/crypto"),
            ModuleSpecifier::parse("cordis-package://t057-dsh-crypto/")?,
        )],
        [],
    )?;
    let mut output = std::io::stdout().lock();
    for (name, bytes) in graph.evidence_files() {
        writeln!(output, "{} {}", name.len(), bytes.len())?;
        output.write_all(name.as_bytes())?;
        output.write_all(&bytes)?;
    }
    Ok(())
}
