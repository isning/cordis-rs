import { createHash } from 'node:crypto'
import { readFile } from 'node:fs/promises'
import { resolve } from 'node:path'

const root = resolve(import.meta.dirname, '..')
const read = async (path) => JSON.parse(await readFile(resolve(root, path), 'utf8'))
const bytes = async (path) => readFile(resolve(root, path))
const sha256 = (value) => createHash('sha256').update(value).digest('hex')
const [plan, source, coverage, ledger] = await Promise.all([
  read('docs/production/dependency-plan.json'), read('docs/production/dependency-source.json'),
  read('docs/production/decision-coverage.json'), read('docs/production/evidence-ledger.json')
])
if (plan.schemaVersion !== 1 || plan.tickets.length !== 120) throw new Error('plan must contain exactly 120 tickets')
if (plan.sourceDigests.dependencySourceSha256 !== sha256(await bytes('docs/production/dependency-source.json'))
  || plan.sourceDigests.decisionCoverageSha256 !== sha256(await bytes('docs/production/decision-coverage.json'))) throw new Error('plan source digest drift')
const ids = plan.tickets.map(({ ticket }) => ticket)
if (new Set(ids).size !== 120) throw new Error('ticket IDs must be unique')
for (let n = 1; n <= 120; n++) {
  const ticket = `T${String(n).padStart(3, '0')}`
  const item = plan.tickets.find((entry) => entry.ticket === ticket)
  const authority = source.records.find((entry) => entry.ticket === ticket)
  if (!item || !authority || item.issue !== 111 + n || item.issue !== authority.issue) throw new Error(`ticket/issue mapping mismatch: ${ticket}`)
  if (JSON.stringify(item.approvedDependencies) !== JSON.stringify(authority.approvedDependencies)) throw new Error(`approved dependency drift: ${ticket}`)
  if (JSON.stringify(item.effectiveDependencies) !== JSON.stringify(item.approvedDependencies)
    || JSON.stringify(item.blockers) !== JSON.stringify(item.effectiveDependencies)) throw new Error(`effective dependency drift: ${ticket}`)
  if (!item.objective || !item.inputs.length || item.outputs.length !== 2 || !item.validationClasses.length || !item.validationAssertions.length || !item.stopConditions.length) throw new Error(`incomplete ticket plan: ${ticket}`)
  if (item.outputs[0].contract !== item.objective || item.outputs[1].path !== `target/production/${ticket}/receipt.json`) throw new Error(`output contract drift: ${ticket}`)
  if (JSON.stringify(item.issueAcceptance) !== JSON.stringify(authority.acceptance) || item.issueObjective !== authority.build) throw new Error(`historical issue provenance drift: ${ticket}`)
  if (JSON.stringify(item.validationAssertions.map(({ text }) => text)) !== JSON.stringify(item.acceptance)) throw new Error(`effective acceptance assertion drift: ${ticket}`)
  if (JSON.stringify(item.validationCommand) !== JSON.stringify(['node', 'scripts/validate-ticket-evidence.mjs', ticket, `target/production/${ticket}/receipt.json`])) throw new Error(`validation command drift: ${ticket}`)
  for (const dependency of item.effectiveDependencies) {
    const dep = plan.tickets.find((entry) => entry.ticket === dependency)
    if (!dep || Number(dependency.slice(1)) >= n || dep.wave > item.wave) throw new Error(`invalid dependency order: ${dependency} -> ${ticket}`)
  }
}
const dependsOn = (consumerId, prerequisiteId, seen = new Set()) => {
  if (consumerId === prerequisiteId) return true
  if (seen.has(consumerId)) return false
  seen.add(consumerId)
  const consumer = plan.tickets.find(({ ticket }) => ticket === consumerId)
  return consumer?.effectiveDependencies.some((dependency) => dependsOn(dependency, prerequisiteId, seen)) ?? false
}
for (const gate of plan.publicApiGates) {
  if (!gate.prerequisiteTickets.length || !gate.consumerTickets.length) throw new Error(`empty public API gate: ${gate.id}`)
  for (const consumer of gate.consumerTickets) for (const prerequisite of gate.prerequisiteTickets) {
    if (!dependsOn(consumer, prerequisite)) throw new Error(`public API gate is not dependency-enforced: ${gate.id}/${prerequisite}->${consumer}`)
  }
}
const expectedDecisions = [...Array.from({ length: 16 }, (_, n) => `D${String(n).padStart(2, '0')}`), 'R5', 'P1', 'P2', 'P3', 'P4', 'P5']
if (JSON.stringify(coverage.decisions.map(({ id }) => id).sort()) !== JSON.stringify(expectedDecisions.sort())) throw new Error('decision inventory mismatch')
for (const decision of coverage.decisions) {
  if (!decision.ownerTickets.length || !decision.ownerTickets.every((id) => ids.includes(id))) throw new Error(`decision has no valid owner: ${decision.id}`)
}
const t082 = plan.tickets.find(({ ticket }) => ticket === 'T082')
const historical = plan.immutableEvidence.find(({ ticket }) => ticket === 'T082')?.canonicalGate
if (t082.status !== 'stage-evidenced-promotion-pending' || historical?.passed !== 4 || historical?.total !== 8
  || historical?.status !== 'historical-non-green' || historical?.rerunForbidden !== true) throw new Error('T082 historical evidence was rewritten')
const forbidden = ['permission', 'grant', 'allowlist', 'controlled-filesystem', 'configurable budget', 'policy revoke']
const serializedPrerequisites = plan.tickets.flatMap(({ inputs }) => inputs).join(' ').toLowerCase()
for (const term of forbidden) if (serializedPrerequisites.includes(term)) throw new Error(`superseded prerequisite returned: ${term}`)
for (const ticket of ['T089', 'T090', 'T111', 'T113']) if (!plan.tickets.find((entry) => entry.ticket === ticket).supersessions.length) throw new Error(`missing supersession: ${ticket}`)
for (const ticket of ['T089', 'T090', 'T110', 'T111', 'T113']) {
  const item = plan.tickets.find((entry) => entry.ticket === ticket)
  if (JSON.stringify(item.acceptance) === JSON.stringify(item.issueAcceptance)) throw new Error(`superseded contract was not rewritten: ${ticket}`)
}
if (plan.tickets.find(({ ticket }) => ticket === 'T109').issue !== 220) throw new Error('ticket T109 confused with historical issue #109')
const expectedLedger = plan.tickets.map(({ ticket, status, evidence, validationClasses }) => ({ ticket, status, evidence, validationClasses }))
if (ledger.schemaVersion !== plan.schemaVersion || ledger.planVersion !== plan.planVersion
  || JSON.stringify(ledger.historicalResults) !== JSON.stringify(plan.immutableEvidence)
  || JSON.stringify(ledger.records) !== JSON.stringify(expectedLedger)) throw new Error('evidence ledger mismatch')
for (const id of ['compatibility-manifest', 'migration-guide', 'security-boundary', 'threat-model', 'signed-artifact-provenance']) {
  if (!plan.releaseArtifacts.some((artifact) => artifact.id === id && ids.includes(artifact.ownerTicket) && artifact.status === 'planned')) throw new Error(`missing release artifact plan: ${id}`)
}
if (!plan.ownership.upstream.length || !plan.ownership.external.length || !plan.ownership.acceptanceOnly.length) throw new Error('ownership boundaries are incomplete')
await readFile(resolve(root, 'scripts/validate-ticket-evidence.mjs'))
console.log('validated 120-ticket production dependency plan and immutable T082 evidence')
