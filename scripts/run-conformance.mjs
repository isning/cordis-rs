import { fileURLToPath } from 'node:url'
import { mkdir, mkdtemp, open, readFile, writeFile } from 'node:fs/promises'
import { dirname, basename, resolve } from 'node:path'
import { installSupervisorSignalHandlers, runSupervised } from './fault-process-supervisor.mjs'

import { sha256 } from './interop-conformance-evidence.mjs'

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..')
installSupervisorSignalHandlers()
const owners = JSON.parse(await readFile(resolve(root, 'conformance/owner-tests.json'), 'utf8')).owners
const separator = process.argv.indexOf('--')
const ownerId = process.argv[2]
if (!ownerId || separator !== 3 || separator === process.argv.length - 1) {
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
if (!Number.isInteger(timeoutMs) || timeoutMs < 1_000 || timeoutMs > 2_147_483_647) {
  throw new Error('CORDIS_CONFORMANCE_TIMEOUT_MS must be an integer from 1000 through 2147483647')
}
const outputRoot = resolve(root, 'target/conformance')
await mkdir(outputRoot, { recursive: true })
const directory = await mkdtemp(resolve(outputRoot, `${Date.now()}-`))
const runId = basename(directory)
const logPath = resolve(directory, `${ownerId}.log`)
const log = await open(logPath, 'wx')
let failure
try {
  await runSupervised(program, args, {
    cwd: root, logFd: log.fd, timeoutMs, terminationGraceMs: 2_000, killWaitMs: 5_000,
  })
} catch (error) {
  failure = error
} finally {
  await log.close()
}
const result = {
  id: ownerId,
  command: [program, ...args],
  executionStatus: failure ? 'failed' : 'command-succeeded',
  semanticStatus: 'unverified',
  diagnostic: failure?.message ?? null,
  logPath: `target/conformance/${runId}/${ownerId}.log`,
  logSha256: sha256(await readFile(logPath)),
}
const receipt = { schemaVersion: 1, runId, selectedOwners: [ownerId], results: [result] }
await writeFile(resolve(directory, 'receipt.json'), `${JSON.stringify(receipt, null, 2)}\n`, { flag: 'wx' })
if (failure) process.exitCode = 1
