# T030A — core-owned dynamic Service occurrences

Issue: `isning/mygo-int#232`

## Result

The existing core `ServiceStore` now owns both native typed Service occurrences
and executor-local dynamic occurrences. The foreign seam adds no provider,
availability, dependency, or cleanup table.

The small public model is:

```text
ServiceName + ExecutorLocalContract + Context Realm
    -> ServiceOccurrenceId + ExecutorLocalValue
```

- `ServiceName` owns runtime text; adapters never leak a string to obtain a
  `'static` name.
- `ExecutorLocalContract` is exact across executor family, binding ABI, and
  local contract identity.
- `ExecutorLocalValue` is an opaque local identity wrapped with its exact
  contract and issuing provider generation. V8 objects, functions,
  constructors, Symbols, and engine handles remain in their compatibility
  domain. Domain code has a stable `validate` seam before dereference.
- values are issued by a foreign Context capability. An old wrapper becomes
  stale on restart and cannot be republished by the replacement generation;
  preserving local object identity requires an explicit rebind that creates a
  new generation-bound wrapper without reviving the old one.
- publication and reference capabilities bind to exact provider occurrence and
  consumer/provider generations. Restart, replacement, failure, and disposal
  cannot silently rebind them.
- `InjectSpec::require_executor_local` becomes an exact Fiber-owned dependency
  edge. Missing occurrences and Runtime-lifetime contract mismatch are
  distinct `DependencyDiagnosis` values. Existing name-only native inject
  declarations remain unchanged.

Native `Service`, `Context::provide`, `Context::try_service`, isolation,
visibility transitions, dependency drift, observation, and generation cleanup
continue through the same store and lifecycle journal.

## TDD evidence

The first RED failed because the core exposed no runtime Service name, exact
executor-local contract/value, publication, or lookup operation. The next RED
failed because `InjectSpec` could not declare an exact executor-local contract.

The focused tests then proved:

1. owned runtime names, publication, exact lookup, withdrawal, and stale refs;
2. exact Context realm placement and Runtime-lifetime contract binding;
3. Pending → Active → Pending → Active dependency convergence across fresh
   occurrences without old-reference rebinding;
4. provider and consumer generation restart/disposal, stale value wrappers,
   rejected old-wrapper republication, explicit new-generation rebind, and
   zero terminal Service rows;
5. exact dynamic dependency mismatch remains Pending but reports
   `ContractMismatch`, never `Missing`;
6. native typed and executor-local contracts share one name/contract table.

## Verification

```bash
cargo test -p cordis-core --features internal-api \
  --lib \
  --test dynamic_service_occurrence \
  --test service_v3 \
  --test generation_ownership \
  --test configuration \
  --test context \
  --test context_equivalence

cargo test -p cordis-executor --features experimental-foreign
cargo check --workspace --all-targets
cargo rustdoc -p cordis-core --features internal-api -- -D warnings
cargo rustdoc -p cordis-executor --features experimental-foreign -- -D warnings
cargo fmt --all -- --check
git diff --check
```

The complete default core suite reaches the repository's two already-recorded
Rust 1.99.1 trybuild diagnostic-text differences. The repository pins Rust
1.98.1; semantic tests and all unrelated compile tests passed before those two
baseline mismatches stopped the command.

## Deliberate limits

- No V8 object table, Context Proxy, callable Service behavior, portable
  contract, serialization, WIT, or product package format is implemented.
- A compatibility domain may later map `ExecutorLocalValue` identities to
  engine objects. It must validate the generation-bound wrapper before every
  dereference. That map is object storage only; Service availability and
  occurrence truth remain in core.
- Dependency mismatch is exposed as a live Fiber diagnostic projection. A
  future observation payload may mirror it without becoming another source of
  dependency truth.
