import { mkdir, open, readFile, writeFile } from 'node:fs/promises'
import { createHash, randomBytes } from 'node:crypto'
import { resolve } from 'node:path'
import { installSupervisorSignalHandlers, runSupervised } from './t107-process-supervisor.mjs'

const root = resolve(import.meta.dirname, '..')
process.chdir(root)
installSupervisorSignalHandlers()
const owners = JSON.parse(await readFile(resolve(root, 'conformance/owner-tests.json'), 'utf8')).owners
const separator = process.argv.indexOf('--')
const ownerId = process.argv[2]
if (!ownerId || separator < 0 || separator === process.argv.length - 1) {
  console.log(`usage: node scripts/run-conformance.mjs OWNER -- PROGRAM [ARG ...]\navailable owners: ${owners.map(({ id }) => id).join(', ')}`)
  process.exit(ownerId ? 2 : 0)
}
const owner = owners.find(({ id }) => id === ownerId)
if (!owner) throw new Error(`unknown conformance owner: ${ownerId}`)
const [program, ...args] = process.argv.slice(separator + 1)
const expectedProgram = owner.verifierPath.endsWith('.mjs') ? 'node' : 'bash'
if (program !== expectedProgram || args[0] !== owner.verifierPath) {
  throw new Error(`owner ${ownerId} must execute ${expectedProgram} ${owner.verifierPath}`)
}
const timeoutMs = Number(process.env.CORDIS_CONFORMANCE_TIMEOUT_MS ?? 1_800_000)
if (!Number.isSafeInteger(timeoutMs) || timeoutMs < 1_000) throw new Error('CORDIS_CONFORMANCE_TIMEOUT_MS must be a safe integer >= 1000')
const runId = `${Date.now()}-${randomBytes(4).toString('hex')}`
const outputRoot = resolve(root, 'target/conformance', runId)
await mkdir(outputRoot, { recursive: true })
const results = []
{
  const logPath = resolve(outputRoot, `${ownerId}.log`)
  const log = await open(logPath, 'w')
  let failure
  try {
    await runSupervised(program, args, { logFd: log.fd, timeoutMs, terminationGraceMs: 2_000, killWaitMs: 5_000 })
  } catch (error) {
    failure = error
  }
  await log.close()
  const bytes = await readFile(logPath)
  results.push({ id: ownerId, command: [program, ...args], executionStatus: failure ? 'failed' : 'command-succeeded', semanticStatus: 'unverified', diagnostic: failure?.message ?? null, logPath: `target/conformance/${runId}/${ownerId}.log`, logSha256: createHash('sha256').update(bytes).digest('hex') })
}
const receipt = { schemaVersion: 1, runId, selectedOwners: [ownerId], results }
await writeFile(resolve(outputRoot, 'receipt.json'), `${JSON.stringify(receipt, null, 2)}\n`)
if (results.some(({ executionStatus }) => executionStatus !== 'command-succeeded')) process.exitCode = 1
