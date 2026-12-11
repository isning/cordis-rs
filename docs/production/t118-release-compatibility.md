# T118 release compatibility evidence

Generate a framework preview from a clean staged tree or checkout.

```sh
node scripts/verify-t118.mjs framework
node --test scripts/test-t118-release.mjs
```

The preview writes the compatibility manifest and deviation report under
`target/release-evidence/framework/`. Applicable rows are unverified. The
matrix's historical status is preserved separately as `matrixStatus`. Each
out-of-profile row points to its source row and digest. Profile-level exclusions
come from the versioned exclusions file. The V8 binding and Wasmtime coordinates
come from Cargo.lock. The V8 runtime version is a release-build observation.

## Final evidence contract

The release evidence owner must run the T117 differential with the packaged Host
and execute the release conformance cases on the same source tree. The owner
publishes the successful T117 receipt in its plan-owned directory. An independent
approval supplies the SHA-256 of that receipt through
`CORDIS_T118_APPROVED_T117_SHA256`. Obtain it from the approving release workflow.
A digest computed locally from an arbitrary receipt supplies integrity alone.

The T117 receipt uses the existing plan assertion and log contract, with
`sourceRevision`, `sourceTree` and a `releaseEvidence` descriptor containing
`path` and `sha256`. The referenced JSON has these fields.

- `schemaVersion` is 1, `status` is `pass`, and `sourceTree` identifies the
  release source. `inputs` contains the same path-to-digest map as the manifest.
- `build` records `profile` as `release`, `target` as
  `x86_64-unknown-linux-gnu`, the locked `v8Binding` version and the packaged
  Host's `v8RuntimeVersion` with `v8RuntimeSource` set to
  `v8::V8::get_version`.
- `dsh` records the pinned `commit` and the verified checkout `tree`.
- `artifacts` binds the Host, runtime export, manifest, native audit, paired
  build result and build logs, runtime isolation, both sides' traces and live
  inventories, Rust row receipts, comparator output, and conformance proof.
  Each descriptor contains a path relative to the T117 evidence directory
  and a SHA-256 digest. The paired-build attestation also binds the compared
  evidence to the release Host and runtime closure.
- `rows` contains exactly one result per matrix case with `id`, `profileId`,
  `platformId` and `status`. Use `pass` for observed successful applicable
  cases and `out-of-profile` for exclusions already defined by the matrix.
  The result must match the `conformance` artifact exactly. Set
  `CORDIS_CONFORMANCE_RELEASE_PROOF` to a fresh output file when running
  `scripts/validate-conformance.mjs release` with all owner verifiers.
  The verifier writes the proof only after successful runtime validation.

Set `CORDIS_T118_DSH_ROOT` and `CORDIS_T118_ORACLE_DIR` to the prepared DSH
checkout and T117 oracle directory. Keep the evidence inputs immutable during
generation and validation.

```sh
node scripts/verify-t118.mjs final
node scripts/validate-ticket-evidence.mjs T118 target/production/T118/receipt.json
```

Final mode validates the T117 receipt, hashes the artifacts, checks exact
coverage and reruns the T117 comparator. It writes the two documents under
`target/release-evidence/` and writes the T118 receipt last. The plan validator
reconstructs all three documents from the current source and evidence and
compares their exact bytes. Each verification failure records its phase and
terminal status in `target/production/T118/failure.json`. Use fresh output
paths for a new result. The transitional replay summary is insufficient for
final mode because it lacks the approved receipt and complete release evidence.
