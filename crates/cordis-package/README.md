# cordis-package

`cordis-package` prepares existing JavaScript `package.json` metadata and ESM
module graphs for a Cordis executor without asking package authors for another
manifest, wrapper, adapter import, or source transform.

The crate does not execute JavaScript. It validates and freezes the source
information that a later executor needs:

- package name, version and module kind;
- root and subpath exports, preserving condition and alternative order;
- legacy `module` and `main` entry candidates;
- dependencies and peer dependencies, including optional peers;
- caller-selected application metadata such as existing `cordis` or `dsh`
  declarations;
- exact manifest and caller-supplied package-content SHA-256 identities.

All package-relative paths are validated before they enter the prepared value.
Absolute paths, traversal, colons, backslashes, ASCII/Bidi controls, encoded
traversal/separators and case-insensitive `node_modules` targets are rejected.

The module graph builder can consume an exact package-relative entry or select
an exact declared export under a caller-supplied condition set. It:

- stores each unchanged source once under a canonical package-relative ID;
- reuses and resets a single Oxc `Allocator` across the graph traversal;
- preserves static versus literal dynamic edges, cycles and external requests;
- hashes manifest identity, entry, source identities and edge structure into a
  deterministic graph identity;
- rejects non-literal dynamic imports, parse failures, missing files, bare `.`
  or `..` escapes, and path or symlink escape without publishing a partial graph.

Wildcard export matching, dependency package lookup, CommonJS, runtime
evaluation and environment URL loading remain later resolver/runner
responsibilities. Graph analysis uses the MIT-licensed Oxc parser and module
lexer `0.38.0`; it does not rewrite the parsed source.

## Pure Level-0 target identity and Loader catalog layering

`cordis-package` defines the pure Level-0 target provenance and receipt types
(`PreparedTargetSpec`, `PreparedTargetIdentity`, `TargetPhase`, `TargetFailure`,
`CatalogFingerprint`, and `CatalogResolveError`) with zero `cordis-core` or
`cordis-loader` dependencies.

Loader's synchronous `PluginResolver` adapter (`PreparedTargetCatalogBuilder`
and `PreparedTargetCatalog`) lives in `cordis-loader::package_catalog`, keeping
one Loader `EntryOutcome` per occurrence while preserving exact pre-lifecycle
phase diagnostics.

```rust,no_run
use std::path::Path;
use cordis_package::{PackageReader, PackageSource};

let package = PackageReader::new()
    .capture_extension("cordis")
    .capture_extension("dsh")
    .read(PackageSource::path(Path::new("node_modules/example/package.json")))?;

println!("{}", package.name());
# Ok::<(), cordis_package::PackageError>(())
```

The R5 official-oracle fixture graph is fixed at
`b2672ac14b1ede922a517228a5c990d21cdf71af1bedde7cf72ac0989ef232a0`.
