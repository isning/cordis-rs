import { createHash } from 'node:crypto'
import { readFile } from 'node:fs/promises'
import { resolve } from 'node:path'

const [ticketId, receiptArgument] = process.argv.slice(2)
if (!ticketId || !receiptArgument) throw new Error('usage: node scripts/validate-ticket-evidence.mjs TICKET RECEIPT')
const root = resolve(import.meta.dirname, '..')
const plan = JSON.parse(await readFile(resolve(root, 'docs/production/dependency-plan.json'), 'utf8'))
const ticket = plan.tickets.find(({ ticket }) => ticket === ticketId)
if (!ticket) throw new Error(`unknown production ticket: ${ticketId}`)
const receiptPath = resolve(root, receiptArgument)
if (!receiptPath.startsWith(`${resolve(root, 'target/production', ticketId)}/`)) throw new Error('receipt must be owned by the ticket evidence directory')
const receipt = JSON.parse(await readFile(receiptPath, 'utf8'))
if (receipt.schemaVersion !== 1 || receipt.ticket !== ticketId || receipt.status !== 'pass' || !/^[0-9a-f]{40}$/.test(receipt.sourceRevision)) throw new Error('invalid ticket receipt identity or status')
const expected = ticket.validationAssertions.map(({ id }) => id).sort()
const observed = receipt.assertions?.map(({ id }) => id).sort() ?? []
if (new Set(observed).size !== observed.length || JSON.stringify(observed) !== JSON.stringify(expected)) throw new Error('ticket assertion inventory mismatch')
if (ticketId === 'T117') {
  const { validateT117 } = await import('./verify-t117.mjs')
  validateT117(root, receiptPath, receipt, ticket)
} else if (ticketId === 'T120') {
  const { validateT120 } = await import('./verify-t120.mjs')
  validateT120(receiptPath, receipt)
} else if (ticketId === 'T119') {
  const { validateT119 } = await import('./validate-t119.mjs')
  validateT119(root, receiptPath, receipt, ticket)
} else if (ticketId === 'T114') {
  const { validateT114 } = await import('./verify-t114.mjs')
  await validateT114(receiptPath, receipt, ticket)
} else if (ticketId === 'T115') {
  const { validateT115 } = await import('./verify-t115.mjs')
  await validateT115(receiptPath, receipt, ticket)
} else if (ticketId === 'T118') {
  const { validateT118 } = await import('./verify-t118.mjs')
  validateT118(receiptPath)
} else if (ticketId === 'T111') {
  const { validate } = await import('./verify-t111.mjs')
  for (const { log } of [...receipt.owners, ...receipt.mutations]) {
    if (!resolve(root, log).startsWith(`${resolve(root, 'target/production', ticketId)}/`)) throw new Error('owner log escapes ticket evidence directory')
  }
  validate(receipt)
} else {
  for (const assertion of receipt.assertions) {
    if (assertion.status !== 'pass' || !assertion.ownerTest || !assertion.logPath || !/^[0-9a-f]{64}$/.test(assertion.logSha256)) throw new Error(`incomplete assertion evidence: ${assertion.id}`)
    const logPath = resolve(root, assertion.logPath)
    if (!logPath.startsWith(`${resolve(root, 'target/production', ticketId)}/`)) throw new Error(`assertion log escapes ticket evidence directory: ${assertion.id}`)
    const bytes = await readFile(logPath)
    if (createHash('sha256').update(bytes).digest('hex') !== assertion.logSha256) throw new Error(`assertion log digest mismatch: ${assertion.id}`)
  }
}
console.log(`validated ${ticketId} receipt with ${expected.length} acceptance assertions`)
