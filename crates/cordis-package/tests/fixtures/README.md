# Fixture provenance

These files are byte-for-byte copies of existing package manifests. They are
inputs, not Cordis-rs-specific manifests.

- `official-cordis-core/package.json` and
  `cordis-package-manager-0.1.0.package.json` come from
  `cordiverse/cordis@911b19dc13d7c48475ac015682be4d6677d31491`.
- `dsh-ui-session-0.2.2-rc.1.package.json` comes from
  `deepseek-ai/deepseek-harness@fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159`.

Their exact SHA-256 values are asserted by the integration tests so accidental
fixture edits fail visibly.

`official-js-compat/` is a byte-for-byte subset of the R5 differential oracle
fixture package frozen by MyGO for `cordiverse/cordis@911b19d…`. The same
`package.json`, scenario and module source bytes are executed by the official
runner; this crate only prepares their module graph and never rewrites them.

`official-cordis-core/` contains the byte-identical `packages/core/package.json`
and built `lib/index.js` from that same Cordis pin. It proves exact package-root
export selection and retained external edges without a compatibility entry.

`adversarial-js/` contains local negative regular-file fixtures (`invalid.mjs`
intentionally fails JavaScript parsing, `nonliteral.mjs` exercises dynamic
import rejection, `missing.mjs` exercises missing relative imports, and
`common.cjs` exercises CommonJS rejection). Symlink-escape fixtures are created
dynamically inside per-test `TempDir` sandboxes so the repository contains zero
committed symbolic links.
