# T120 release gate and operator runbook

Policy version 1. Scope and acceptance are recorded in the
[dependency plan](dependency-plan.json) and [T120](https://github.com/isning/mygo-int/issues/231).
Publication requires a validated T120 receipt for the candidate being shipped.

## Profile boundaries

- **Minimal JavaScript exact** covers pinned public Cordis plugin behavior for
  Cordis 4.0.0-rc.13 at `911b19dc13d7c48475ac015682be4d6677d31491`, with unchanged
  packages and the minimal ECMAScript environment on canonical Linux x86_64.
  The release manifest binds the fixture and engine coordinates and records
  pass and out-of-profile rows. Cordis-rs owns lifecycle and publication.
  JavaScript identity is local to its Compatibility Domain. Cross-language
  use needs an explicit versioned portable contract and adapter.
- **Restricted environment coverage** means running within an explicitly
  selected environment profile and its supported APIs. The minimal environment
  excludes the general Node and Web profiles. Private imports and undocumented
  storage mutation are outside the exact contract. The DSH Web result applies
  to the pinned Node-backed DSH graph and exercised paths. Use
  [profiles](../../conformance/profiles.json), [platforms](../../conformance/platforms.json)
  and [exclusions](../../conformance/exclusions.json) as the coverage authority.
- **Trust** is an independent deployment decision. Native, same-process V8
  exact and [trusted WASIp2](../prototypes/t089-wasi-host-passthrough.md) require
  trusted plugins. The latter receives the host facilities configured on its
  generation-local WASI context. For untrusted workloads, require an external
  isolation boundary with independent credential, filesystem, network and
  resource controls before admitting a plugin. This release gate confers no
  certification of that isolation.

## Upgrade and release verification

1. Record the current deployment's artifact manifest and runtime export digests,
   configuration and state snapshot, plugin graph, and profile coordinates.
   Retain the verified previous artifact and test state restore before rollout.
2. Stage the complete candidate. Review changes to the Cordis pin, environment,
   plugins, engine and toolchain, WIT ABI, platform and packaging separately.
   Update the matrix and exclusions through their owners when coverage changes.
   Re-run affected owners with their official fixtures. Preserve T114's reviewed
   historical tree boundaries and T116's Linux benchmark scope. If changes
   invalidate a historical result, stop and obtain a new review and update its
   pinned authority.
3. Collect the six plan-owned receipts and their original referenced evidence.
   T115 requires a candidate-tree receipt and its independently reviewed digest
   in `CORDIS_T120_APPROVED_T115_SHA256`. Obtain it from the T115 reviewer after
   platform, toolchain and cache checks pass. T116 uses the digest pinned in
   the versioned gate from the T116 review. T114 uses its own verifier and
   retained evidence roots. Keep T117, T118 and T119 on the same staged tree and
   revision and supply the approval digests and differential inputs required by
   [T118](t118-release-compatibility.md) and [T119](t119-reproducible-artifact.md).
4. Run `node scripts/verify-t120.mjs` and then
   `node scripts/validate-ticket-evidence.mjs T120 target/production/T120/receipt.json`.
   Preserve the receipt, referenced stage report, prerequisite receipts and
   artifacts together. Each attempt records its report or phased failure under
   `target/production/T120/run-*/`. Archive a previous canonical receipt with its
   evidence before publishing a replacement. Validation recomputes the report
   from the staged candidate and owner evidence.
5. Deploy to a canary using the verified artifact and its pinned runtime closure.
   Exercise startup, authentication, plugin activation and shutdown under the
   deployment configuration. Promote after the canary matches the validated
   profile, differential and cleanup outcomes.

## Stop and roll back

Stop promotion on missing, altered or mismatched evidence, any mandatory
in-profile exact failure or waiver, unreviewed scope changes, reproducibility
failure, shadow authority, stale publication or rebinding, duplicate or
incomplete cleanup, or a nonzero terminal ledger. Record the failing phase,
candidate digest, profile, and terminal outcome. Retain failure evidence and
keep the prior deployment serving where possible.

If the candidate has taken traffic, stop new admission, drain and retire its
Runtime and resources, then restore the previous verified artifact, runtime
closure and configuration. Restore the compatible state snapshot if candidate
writes made state incompatible. If drain fails, isolate the candidate and
confirm process termination and resource release before restarting service.
Start a fresh Runtime and acquire fresh handles. Verify authentication,
activation and shutdown on the restored release before resuming traffic.
