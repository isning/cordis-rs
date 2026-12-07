import { createHash } from 'node:crypto'
import { readFile, writeFile } from 'node:fs/promises'
import { resolve } from 'node:path'

const root = resolve(import.meta.dirname, '..')
const sourcePath = 'docs/production/dependency-source.json'
const decisionPath = 'docs/production/decision-coverage.json'
const sourceBytes = await readFile(resolve(root, sourcePath))
const decisionBytes = await readFile(resolve(root, decisionPath))
const source = JSON.parse(sourceBytes)
const decisions = JSON.parse(decisionBytes)
const sha256 = (bytes) => createHash('sha256').update(bytes).digest('hex')
const number = (ticket) => Number(ticket.slice(1))
const wave = (n) => n <= 5 ? 0 : n <= 24 ? 1 : n <= 53 ? 2 : n <= 92 ? 3 : n <= 101 ? 4 : n <= 113 ? 5 : n <= 116 ? 6 : 7
const status = (n) => n <= 5 ? 'baseline-evidence-input'
  : n === 82 ? 'stage-evidenced-promotion-pending'
    : n <= 101 ? 'prototype-evidenced-production-review-pending'
      : 'planned'
const ownerLayer = (n) => n <= 24 ? 'upstream-core-executor'
  : n <= 54 ? 'external-js-executor'
    : n <= 82 ? 'external-package-application-acceptance'
      : n <= 92 ? 'external-wasm-executor'
        : n <= 101 ? 'shared-portable-contracts'
          : n <= 113 ? 'hardening'
            : 'release'
const validationClasses = (n) => n <= 5 ? ['inventory', 'oracle', 'provenance']
  : n <= 24 ? ['unit-api', 'deterministic-lifecycle']
    : n <= 54 ? ['official-differential', 'real-v8', 'terminal-ledger']
      : n <= 82 ? ['unchanged-dsh', 'package-graph', 'terminal-ledger']
        : n <= 92 ? ['real-component', 'generated-artifact', 'terminal-ledger']
          : n <= 101 ? ['cross-language', 'generated-artifact', 'ownership']
            : n <= 113 ? ['deterministic-race', 'fault-injection', 'terminal-ledger']
              : n === 116 ? ['benchmark-only'] : ['release-evidence']
const profileCoordinates = (n) => n >= 25 && n <= 54 ? { semantic: 'cordis-4.0.0-rc.13', environment: 'minimal-ecmascript', engine: 'receipt-owned-v8-build' }
  : n >= 55 && n <= 82 ? { semantic: 'cordis-4.0.0-rc.13', environment: 'dsh-application', dsh: '0.2.2-rc.1@fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159' }
    : n >= 83 && n <= 92 ? { semantic: 'portable-contract-0.1.0', environment: 'trusted-wasip2', wit: 'cordis:plugin/plugin@0.1.0', wasmtime: '50.0.1' }
      : n >= 93 && n <= 101 ? { semantic: 'portable-contract-0.1.0', environment: 'rust-js-wasm', wit: 'cordis:plugin/plugin@0.1.0' }
        : n >= 102 && n <= 113 ? { semantic: 'multi-profile-hardening', environment: 'profile-owned' }
          : n >= 114 ? { semantic: 'release-matrix', environment: 'all-claimed-profiles' } : { semantic: 'cordis-rs-v3', environment: 'native' }
const assertionId = (ticket, index, text) => `${ticket}/A${index + 1}/${sha256(Buffer.from(text)).slice(0, 12)}`

const supersessions = new Map([
  ['T089', [{ id: 'trusted-wasip2-passthrough', removes: ['capability-denial', 'grant-policy'], retains: ['generation ownership', 'Store retirement'] }]],
  ['T090', [{ id: 'no-cordis-resource-budgets', removes: ['configurable budgets', 'policy exhaustion'], retains: ['hard interruption', 'healthy-peer isolation'] }]],
  ['T110', [{ id: 'no-budget-exhaustion-prerequisite', removes: ['budget exhaustion'], retains: ['Wasm trap isolation'] }]],
  ['T111', [{ id: 'no-policy-revocation', removes: ['policy revoke'], retains: ['stale-generation authority rejection'] }]],
  ['T113', [{ id: 'no-policy-or-budget-aggregate', removes: ['policy revoke', 'budget exhaustion'], retains: ['terminal-zero hardening'] }]],
])
const effectiveContracts = new Map([
  ['T089', { objective: 'Link official trusted WASIp2 host passthrough without a Cordis authorization layer.', acceptance: ['Official WASIp2 filesystem, network, clocks, random, environment, and stdio adapters execute through the trusted host profile.', 'No Cordis permission, grant, allowlist, configurable-budget, or controlled-filesystem input exists.', 'Cancellation, restart, and disposal retire the generation-owned Store and real ResourceTable entries.'] }],
  ['T090', { objective: 'Run trusted Components without Cordis policy budgets while retaining exact lifecycle interruption.', acceptance: ['Normal workloads are not rejected by Cordis memory, fuel, wall, handle, or in-flight budgets.', 'Hard interruption retires only the target generation and does not poison a healthy peer.', 'Dispose, restart, shutdown, and hard interruption reach zero generation-owned resources.'] }],
  ['T110', { objective: 'Verify Wasm trap and Store failure isolation without a Cordis budget-exhaustion prerequisite.', acceptance: ['A trapped or interrupted Store is retired without affecting another Component sharing the Engine.', 'Deterministic barriers prove exact terminal cleanup with no stale publication or duplicate cleanup.', 'Failure evidence records the original phase, diagnostic, and terminal state.'] }],
  ['T111', { objective: 'Verify retired-generation host authority is stale without introducing policy revocation.', acceptance: ['A retired generation cannot use retained Host capabilities after restart or disposal.', 'The check uses existing generation ownership, not a permission or revocation subsystem.', 'Deterministic evidence reaches the terminal barrier with zero stale publications.'] }],
  ['T113', { objective: 'Aggregate deterministic executor hardening with terminal-zero evidence and no policy/budget prerequisites.', acceptance: ['All retained cancellation, race, trap, interruption, and observation cases reach their unique terminal barriers.', 'No stale publication, duplicate cleanup, deadlock, or resident generation resource remains.', 'The stage report preserves gaps and stop conditions without treating superseded policy or budget clauses as mandatory.'] }],
])
const evidence = (n) => n === 82
  ? ['docs/prototypes/t082-dsh-feature-stage-report.md', 'target/gates/T082 (historical 4/8 logs)']
  : n === 54 ? ['crates/cordis-js-exact-prototype/artifacts/exact-conformance-matrix.json']
    : n === 92 ? ['docs/prototypes/t092-wasm-stage-gate.md']
      : n === 101 ? ['docs/prototypes/t101-interoperability-stage-gate.md']
        : n >= 102 && n <= 113 ? ['docs/prototypes/t107-p5.md (reconciliation input only)']
          : []

const tickets = source.records.map((record) => {
  const n = number(record.ticket)
  const effective = effectiveContracts.get(record.ticket) ?? { objective: record.build, acceptance: record.acceptance }
  return {
    ticket: record.ticket,
    issue: record.issue,
    title: record.title,
    objective: effective.objective,
    issueObjective: record.build,
    issueAcceptance: record.acceptance,
    status: status(n),
    approvedDependencies: record.approvedDependencies,
    effectiveDependencies: record.approvedDependencies,
    supersessions: supersessions.get(record.ticket) ?? [],
    wave: wave(n),
    ownerLayer: ownerLayer(n),
    inputs: [...record.approvedDependencies.map((ticket) => `target/production/${ticket}/receipt.json`), `issue-${record.issue}:acceptance`],
    outputs: [
      { kind: 'implementation-or-evidence', contract: effective.objective },
      { kind: 'validation-receipt', path: `target/production/${record.ticket}/receipt.json` }
    ],
    validationClasses: validationClasses(n),
    validationAssertions: effective.acceptance.map((text, index) => ({ id: assertionId(record.ticket, index, text), text })),
    validationCommand: ['node', 'scripts/validate-ticket-evidence.mjs', record.ticket, `target/production/${record.ticket}/receipt.json`],
    evidence: evidence(n),
    profileCoordinates: profileCoordinates(n),
    publicApiGate: n === 24 || n === 54 || n === 92 || n === 101 ? `${record.ticket}:public-seam-review` : null,
    blockers: record.approvedDependencies,
    stopConditions: ['shadow authority', 'stale publication or rebinding', 'duplicate or incomplete cleanup', 'nonzero terminal ledger'],
    acceptance: effective.acceptance,
  }
})

const plan = {
  schemaVersion: 1,
  planVersion: '2026-11-18.1',
  coordinates: {
    cordis: { version: '4.0.0-rc.13', commit: '911b19dc13d7c48475ac015682be4d6677d31491' },
    dsh: { version: '0.2.2-rc.1', commit: 'fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159' },
    wit: 'cordis:plugin/plugin@0.1.0',
    wasmtime: '50.0.1',
    v8: 'receipt-owned-unresolved-release-coordinate',
    rustToolchain: 'rust-toolchain.toml',
  },
  sourceDigests: { dependencySourceSha256: sha256(sourceBytes), decisionCoverageSha256: sha256(decisionBytes) },
  waves: [
    { id: 0, name: 'evidence-freeze', parallel: 'inventory families may reconcile independently' },
    { id: 1, name: 'public-seam-review', parallel: 'independent API reviews; shared changes remain dependency ordered' },
    { id: 2, name: 'js-and-package-foundation', parallel: 'engine work may prepare against frozen interfaces' },
    { id: 3, name: 'profile-stage-promotion', parallel: 'JS and Wasm tracks are independent after shared seams' },
    { id: 4, name: 'portable-interoperability', parallel: 'direction tracks may run in parallel after schema freeze' },
    { id: 5, name: 'deterministic-hardening', parallel: 'race families use isolated artifacts after T102' },
    { id: 6, name: 'matrix-platform-performance', parallel: 'platform and benchmark work follow T114 and may run together' },
    { id: 7, name: 'unchanged-dsh-release', parallel: 'manifest preparation may begin early; acceptance/signing wait' }
  ],
  ownership: {
    upstream: ['Fiber lifecycle and exact generation admission', 'Service/Event occurrence authority', 'Effect claims and terminal barriers', 'supported semantic APIs'],
    external: ['V8 actor and module domains', 'Wasmtime Engine/Store/Component execution', 'package graphs and environment adapters', 'backend diagnostics and receipts'],
    acceptanceOnly: ['unchanged pinned DSH package graph and official Web client workflow']
  },
  publicApiGates: [
    { id: 'foreign-executor-seam', prerequisiteTickets: ['T016'], consumerTickets: ['T025', 'T083'] },
    { id: 'unchanged-package-seam', prerequisiteTickets: ['T023'], consumerTickets: ['T025'] },
    { id: 'exact-js-profile', prerequisiteTickets: ['T054'], consumerTickets: ['T055', 'T093'] },
    { id: 'trusted-wasm-profile', prerequisiteTickets: ['T092'], consumerTickets: ['T093'] },
    { id: 'portable-interop-profile', prerequisiteTickets: ['T101'], consumerTickets: ['T102'] }
  ],
  tickets,
  decisionCoverage: decisions.decisions,
  immutableEvidence: [
    { ticket: 'T082', canonicalGate: { passed: 4, total: 8, status: 'historical-non-green', rerunForbidden: true, failed: ['clippy', 'test', 'doc', 'latest'], blocker: 'no loadable libclang.so' } }
  ],
  globalStopConditions: [
    'a mandatory behavior requires a shadow JavaScript kernel or private core topology',
    'synchronous compatibility deadlocks or bypasses Core ownership',
    'cleanup loses claims, failures, or terminal barriers',
    'a stale generation publishes or rebinds',
    'an unsupported profile is advertised as exact',
    'mandatory evidence or provenance is missing or altered'
  ],
  releaseArtifacts: [
    { id: 'compatibility-manifest', ownerTicket: 'T118', path: 'target/release-evidence/compatibility-manifest.json', status: 'planned' },
    { id: 'migration-guide', ownerTicket: 'T120', path: 'docs/release/migration.md', status: 'planned' },
    { id: 'security-boundary', ownerTicket: 'T120', path: 'docs/release/security.md', status: 'planned' },
    { id: 'threat-model', ownerTicket: 'T120', path: 'docs/release/threat-model.md', status: 'planned' },
    { id: 'signed-artifact-provenance', ownerTicket: 'T119', path: 'target/release-evidence/provenance.json', status: 'planned' }
  ],
  rollback: 'retain the last evidenced artifact/profile and withdraw unsupported claims; never weaken assertions or rewrite historical receipts'
}
const output = `${JSON.stringify(plan, null, 2)}\n`
const destination = resolve(root, 'docs/production/dependency-plan.json')
const ledger = {
  schemaVersion: 1,
  planVersion: plan.planVersion,
  records: tickets.map(({ ticket, status, evidence, validationClasses }) => ({ ticket, status, evidence, validationClasses })),
  historicalResults: plan.immutableEvidence,
}
const ledgerOutput = `${JSON.stringify(ledger, null, 2)}\n`
const ledgerDestination = resolve(root, 'docs/production/evidence-ledger.json')
if (process.argv.includes('--check')) {
  if (await readFile(destination, 'utf8') !== output) throw new Error('dependency-plan.json is stale')
  if (await readFile(ledgerDestination, 'utf8') !== ledgerOutput) throw new Error('evidence-ledger.json is stale')
} else {
  await writeFile(destination, output)
  await writeFile(ledgerDestination, ledgerOutput)
}
