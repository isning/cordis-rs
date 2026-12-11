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
Absolute paths, traversal, backslashes, encoded traversal/separators and
`node_modules` targets are rejected.

The module graph builder can consume an exact package-relative entry or select
an exact declared export under a caller-supplied condition set. It:

- stores each unchanged source once under a canonical package-relative ID;
- preserves static versus literal dynamic edges, cycles and external requests;
- hashes manifest identity, entry, source identities and edge structure into a
  deterministic graph identity;
- rejects non-literal dynamic imports, parse failures, missing files and path or
  symlink escape without publishing a partial graph.

Wildcard export matching, dependency package lookup, CommonJS, runtime
evaluation and environment URL loading remain later resolver/runner
responsibilities. Graph analysis uses the MIT-licensed Oxc parser and module
lexer `0.38.0`; it does not rewrite the parsed source.

## One catalog, one Loader outcome line

`PreparedTargetCatalogBuilder` publishes one immutable, fingerprinted catalog
whose exact resolve keys are unique. Each binding retains package, artifact,
module-graph, executor ABI and compatibility-profile provenance plus either:

- a ready, synchronous, no-I/O occurrence preparer; or
- a failed acquisition, integrity, trust, graph, ABI or compile result.

The finished `PreparedTargetCatalog` implements Loader's ordinary
`PluginResolver`. A `LoadPlan` therefore retains exactly one `EntryOutcome` per
occurrence: package preparation errors become that entry's resolver failure,
while initial apply errors remain Loader lifecycle failures. There is no
package outcome tree, runtime guessing, wrapper module or source transform.
Package/module dependency resolution is separate from occurrence-level Cordis
Service `inject` declarations.

The catalog is the synchronous handoff, not an executor. V8 actor admission,
virtual `cordis` modules and JavaScript evaluation are later layers.

```rust
use cordis_package::PackageReader;

let package = PackageReader::new()
    .capture_extension("cordis")
    .capture_extension("dsh")
    .read_path("node_modules/example/package.json")?;

println!("{}", package.name());
# Ok::<(), cordis_package::PackageError>(())
```

The R5 official-oracle fixture graph is fixed at
`b2672ac14b1ede922a517228a5c990d21cdf71af1bedde7cf72ac0989ef232a0`.

The repository test suite runs catalog structure and phase-boundary checks
without external fixtures. To repeat the T023 acceptance against the exact
unchanged T004 package source, point the ignored focused test at that verified
fixture checkout:

```bash
CORDIS_T004_FIXTURE_ROOT=/path/to/mygo/scripts/cordis-rs/js-compat/fixtures \
  cargo test -p cordis-package --test catalog_load_plan \
  unchanged_t004_package_resolves_through_one_catalog_and_load_plan -- --ignored
```

The test checks the unchanged entry digest
`71cea0f5b2a8fb499294c2b48ac12732e42699fa1175d6dfc3bd3fcfab36e113`
and full entry-graph digest
`00e40b909d6c659972031585bfa3dbccc900a8f52f6086027acf8354c2e27e4d`.
It supplies the declared package digest
`2d9b4d69cb6f6ddb253252a417449c9cd5e094c37249f37298271ccdef482824`
as provenance and verifies that the catalog retains it.
