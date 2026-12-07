# T038 mixin and configured inject

Ticket: `isning/mygo-int#149`

## Boundary

The unchanged fixture covers all public inject declaration shapes used by the
official runtime: absent declarations, required-name arrays, and configured
objects with the official `symbols.checkProto` inheritance marker. It also
observes an undeclared optional Service through `ctx.get()`,
projects method/value/writable properties with `ctx.mixin()`, and compares
method binding, object and Symbol identity, ordering, missing-property errors,
the public thenable Effect return shape, restart, rollback, recovery, disposal,
and terminal cleanup.

The official Cordis runner and Cordis-rs execute the same fixture bytes. The
checked artifact records the complete ordered checkpoint trace and the exact
official failure shape.

## Authority

Required dependency names enter the existing core `InjectSpec`; core alone
parks the consumer while either required Service occurrence is missing and
restarts it when dependency visibility changes. The optional name is not
declared and is resolved only by the existing core Service lookup. Configured
inject values remain V8 identities attached to the read-only Fiber projection;
they cannot admit a dependency or drive lifecycle.

Mixin visibility lives in a Runtime-local core store. Registration crosses the
same exact-generation gated-publish protocol as other generation-owned
resources, and cleanup removes the exact occurrence. Resolution returns only
immutable source/key metadata, after which the ordinary caller Context resolves
the source through the real Service occurrence and realm. The V8 domain keeps
only opaque registration claims and value handles; it has no mixin visibility
table, dependency graph, Service registry, or lifecycle authority.

A focused two-root test proves that a mixin in one Rust Runtime is invisible to
another Runtime sharing the same V8 Compatibility Domain. Disposal and
replacement prove that a registration cannot follow a Fiber into a later
generation. A later-target conflict proves multi-property registration is
atomic; manual withdrawal twice and generation rollback prove exact-at-most-once
cleanup, and a fresh registration immediately afterward proves the target was
released.

## TDD evidence

RED: the focused test failed to compile because no T038 workload or mixin
resource projection existed.

GREEN: the official oracle is byte-compared before the target test. Required
missing/present transitions, optional absent/present restart, array/object/no
inject shapes, mixin removal failure, recovery, two-Runtime isolation, and all
manual/automatic cleanup, atomic conflict, failure rollback, and all terminal
resource counters pass.

Reproduce:

```bash
bash crates/cordis-js-exact-prototype/verify.sh mixin-inject
bash crates/cordis-js-exact-prototype/verify.sh service-shapes
bash crates/cordis-js-exact-prototype/verify.sh service-identity
bash crates/cordis-js-exact-prototype/verify.sh context-proxy
bash crates/cordis-js-exact-prototype/verify.sh config
cargo test --locked -p cordis-core --features internal-api \
  --test dynamic_service_occurrence -- --test-threads=1
cargo test --locked -p cordis-executor --features experimental-foreign
```

Provider replacement and its exact occurrence semantics remain T039.
