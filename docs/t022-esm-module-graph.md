# T022 ESM module graph

Baseline: `cordis-package` from T021 commit
`8cb6d4fe5471356abefd4b4efc948b28b8abb23e`.

## Boundary

`ModuleGraphBuilder` turns a prepared existing package plus one resolved entry
into a deterministic graph. Every package-internal node owns the exact source
bytes and their SHA-256. Static imports, export-from/export-star and literal
dynamic imports retain source order and kind. Bare requests remain external
edges for the later package/environment resolver. A visited identity set makes
cycles finite and preserves one node per canonical module.

The builder selects only exact package exports. It respects declaration-order
conditions and the first active blocked branch. Wildcard subpath matching,
dependency package lookup and CommonJS remain explicit LoadPlan/runner work;
they do not silently fall back here.

All package paths are canonicalized and checked under the canonical package
root. Missing files, symlink escape, invalid UTF-8, parse diagnostics and
non-literal dynamic imports fail the whole preparation with a named phase and
terminal `Failed` state. No partial graph is returned.

Oxc `0.38.0` (`oxc_parser` + `oxc_module_lexer`, MIT, declared Rust 1.76+)
provides the AST-based import classification. It was selected from the
maintained Oxc parser project because its lexer distinguishes static,
export-from/export-star, literal dynamic, non-literal dynamic and `import.meta`
without regex source scanning, while remaining below the original Rust
1.88 MSRV. The workspace now requires Rust 1.97. The graph preserves the
original source bytes. The workspace lock pins all four direct Oxc crates to
the same version.

## Fixed evidence

The unchanged R5 official differential-oracle package supplies the scenario,
cycle, dynamic import, singleton and top-level-await sources. Its graph has five
unique nodes and digest:

```text
b2672ac14b1ede922a517228a5c990d21cdf71af1bedde7cf72ac0989ef232a0
```

The unchanged built `cordis` package root additionally proves that the existing
conditional export selects `./lib/index.js` and retains its `cosmokit` imports
as external requests.

Run:

```bash
cargo test --locked -p cordis-package
cargo clippy --locked -p cordis-package --all-targets -- -D warnings
RUSTDOCFLAGS='-D warnings' cargo doc --locked -p cordis-package --no-deps
```
