# cordis-executor

`cordis-executor` is an unpublished experimental sibling crate for proving a
language-neutral plugin-executor boundary. Its API is disabled by default and
is available only with the `experimental-foreign` feature.

The crate adapts an executor-owned prepared definition and guest instance into
the existing `cordis_core::Plugin` contract. Cordis remains the sole owner of
the Fiber and of terminal cleanup. The executor receives no Registry, Service,
Event, or Effect storage authority.

Foreign Contexts and executor-local handle wrappers retain an opaque,
core-issued generation capability. Validation is exact to the issuing apply:
restart, dependency-driven replacement, failure, or disposal makes the old
capability permanently stale instead of following the Fiber's current
generation. The capability does not expose a native `Context` or add an
executor-owned generation/resource ledger.

The read-only Fiber projection also carries the Runtime's existing permanent
root `FiberId`. Executors may use that correlation identity to preserve one
guest root object per Runtime, but it grants no lookup or lifecycle authority.

The same capability publishes and resolves runtime-named executor-local
Services through core's one authoritative ServiceStore. The executor keeps
only its engine object identities; it never owns a provider, availability,
dependency, occurrence, or cleanup table. Core-issued local-value wrappers
carry the exact executor-local contract and provider generation. Restart makes
the old wrapper stale; retaining the same compatibility-domain object identity
in a new generation requires an explicit rebind operation that creates a new
wrapper.

The experimental native portable adapter is a target for generated Rust
bindings: a binding declares one exact binary contract identity and explicit
non-JSON packet codecs, while Core remains the only Service occurrence and
lifecycle authority. This crate still does not select an engine, package
format, code generator, or released portable ABI. Its experimental names and
signatures are not part of the supported Cordis public compatibility surface.

## Embedded Bun integration test

On Linux, use the [embedded Bun build guide](../../docs/production/embedded-bun-host.md)
to prepare the native library. Set `CORDIS_BUN_EMBED_LIB_DIR` and make the
same library available to the ELF loader at test startup.

```sh
export LD_LIBRARY_PATH="$CORDIS_BUN_EMBED_LIB_DIR"
cargo test --locked -p cordis-executor --features embedded-bun --test embedded_bun
```

With the native library linked, the test exercises Core Service authority
and checks rollback, restart, disposal, idle HTTP progress, and Worker
interruption. Confirm that the test runner reports one test.
