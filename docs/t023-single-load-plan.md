# T023: unchanged package through one LoadPlan

T023 connects the package work from T021/T022 to the existing Loader seam from
D7. It does not introduce a JavaScript executor early.

## Boundary

`PreparedTargetCatalogBuilder` accepts exact, explicit target coordinates and
publishes one immutable `PreparedTargetCatalog`. A key has exactly one binding:

- `Ready` owns a synchronous, no-I/O occurrence preparer that returns the
  existing `PreparedPlugin`;
- `Failed` retains its exact acquisition, integrity, trust, package-graph,
  executor-ABI or compile phase.

The catalog directly implements `PluginResolver`. Loader still owns the one
`LoadPlan`, calls the one resolver binding, admits the returned plugin through
the one `Context::spawn` path, and emits the one `EntryOutcome` row. Unknown
keys remain `UnresolvedKey`; occurrence preparation remains `Resolver`; initial
apply failure remains `Spawn`. No package/executor result tree exists beside
Loader's result.

The lookup key is occurrence resolution identity, not a package name or a
runtime hint. Duplicate catalog keys are structural errors, so executor choice
cannot depend on declaration order or first-success guessing. Artifact and
module-graph digests, explicit executor/ABI, Cordis semantic profile and host
environment profile participate in the catalog fingerprint.

Package imports are not converted into Cordis Service dependencies. The
focused unchanged-package test verifies that the full T004 ESM graph can
contain its original imports while Loader's `PluginRequest::inject()` remains
empty.

## Unchanged source evidence

The acceptance test reads the same T004 package named by T019's
`fixture-source.json`, rather than a copied or generated wrapper:

- package root: `scripts/cordis-rs/js-compat/fixtures`;
- declared package digest:
  `2d9b4d69cb6f6ddb253252a417449c9cd5e094c37249f37298271ccdef482824`;
- `run-official.mjs` digest:
  `71cea0f5b2a8fb499294c2b48ac12732e42699fa1175d6dfc3bd3fcfab36e113`.
- full entry graph digest:
  `00e40b909d6c659972031585bfa3dbccc900a8f52f6086027acf8354c2e27e4d`.

`PackageReader` and `ModuleGraphBuilder` consume those unchanged bytes. The
test-only native probe stands in for a future executor-prepared plugin solely
to prove the catalog-to-Loader lifecycle handoff; it is not inserted into the
package, does not evaluate or transform JavaScript, and makes no JavaScript
compatibility claim. T024 and later tickets own the execution gate and V8
actor.

## TDD evidence

RED was the focused test compiling against the absent
`PreparedTargetCatalogBuilder`/`PreparedTargetIdentity` API. It failed before
any lifecycle execution. GREEN adds only the catalog/resolver adapter and its
tests.

Run ordinary checks:

```bash
cargo test -p cordis-package
cargo test -p cordis-package --test catalog_load_plan
```

Run the exact external-fixture acceptance after acquiring the fixed T004
workspace:

```bash
CORDIS_T004_FIXTURE_ROOT=/path/to/mygo/scripts/cordis-rs/js-compat/fixtures \
  cargo test -p cordis-package --test catalog_load_plan \
  unchanged_t004_package_resolves_through_one_catalog_and_load_plan -- --ignored
```

Failure-boundary tests cover acquisition, integrity, trust, compile,
occurrence resolution, unknown-key resolution and initial lifecycle failure.
Every declaration still contributes exactly one Loader outcome.
