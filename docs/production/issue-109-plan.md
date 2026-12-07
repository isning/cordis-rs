# Issue #109 production dependency plan

This plan reconciles local T001–T107 evidence with the approved T001–T120 source graph. It does
not treat GitHub `OPEN` as proof that local work is absent, and it does not treat prototype evidence
as a supported production API. The machine-readable plan is generated from
`dependency-source.json` and `decision-coverage.json`. `evidence-ledger.json` keeps prototype,
stage, historical canonical, and planned status distinct:

```bash
node scripts/generate-production-plan.mjs --check
node scripts/validate-production-plan.mjs
```

The eight waves preserve dependency order while identifying safe parallel boundaries: evidence
freeze; public seam review; JS/package foundation; JS/Wasm stage promotion; portable interop;
deterministic hardening; matrix/platform/performance; and unchanged-DSH release. Upstream owns
lifecycle and semantic stores. External crates own V8/Wasmtime execution, package graphs,
environment adapters, and diagnostics. DSH remains an unchanged acceptance workload, never a
semantic-core special case.

Every ticket carries its issue objective as an implementation/evidence artifact contract, exact
dependency receipt inputs, acceptance-derived stable assertion IDs, an owned receipt path, profile
coordinates, and the concrete `validate-ticket-evidence.mjs` command. That validator requires every
acceptance assertion to name its owner test and a retained, digest-matching log. `publicApiGates`
are dependency-enforced before their concrete JS, Wasm, package, or interop consumers.

T082 is immutable historical evidence: its one-shot canonical gate is **4/8**, with four lanes
blocked by the unavailable `libclang.so`. It must never be rerun, relabeled green, or overwritten by
a later validation. Its stage evidence may be consumed while production promotion remains pending.

The user ruling removes Cordis-specific permission, grant, allowlist, configurable-budget,
controlled-filesystem, and policy-revocation work. It does not remove generation ownership, stale
authority rejection, cancellation, hard interruption, healthy-peer isolation, or terminal cleanup.
The plan retains each affected issue's original objective and acceptance only as `issueObjective`
and `issueAcceptance`; its executable artifact contract and receipt assertions use the rewritten
effective contract. This prevents obsolete denial, budget, or revocation text from remaining a
mandatory production prerequisite.

Issue #109 is the plan ticket. Ticket T109 is issue #220, the later isolate-poisoning test. The JSON
validator asserts this distinction explicitly.

Promotion stops on shadow authority, private topology, synchronous deadlock, stale publication,
lost cleanup failures, nonzero terminal ledgers, provenance drift, modified/skipped DSH packages,
or a mandatory exact row without oracle evidence. Rollback retains the last evidenced profile and
withdraws unsupported claims; it never weakens assertions or rewrites receipts.
