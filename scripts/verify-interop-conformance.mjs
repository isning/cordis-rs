import { fileURLToPath } from 'node:url'
import { assertAuditedCases, assertEvidenceTree } from './conformance-authority.mjs'
import { mkdir, mkdtemp, open, readFile, writeFile } from 'node:fs/promises'
import { dirname, join, resolve } from 'node:path'
import { installSupervisorSignalHandlers, runSupervised } from './fault-process-supervisor.mjs'
import {
  assertP4Log, canonicalCompiler, p4Catalog, p4Command, p4Completion, p4Owner, p4Platform, p4Scopes, sha256,
} from './interop-conformance-evidence.mjs'

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..')
if (process.argv.length !== 2) {
  throw new Error('P4 verifier takes no arguments')
}
const sourceTree = assertEvidenceTree(root)
const authoritySha256 = await assertAuditedCases(root)
const { toolchain, env, version } = await canonicalCompiler(root)
installSupervisorSignalHandlers()
const outputRoot = join(root, 'target/conformance')
await mkdir(outputRoot, { recursive: true })
const directory = await mkdtemp(join(outputRoot, 'p4-'))
const logPath = join(directory, 'd7-load-plan.log')
const logFile = await open(logPath, 'wx')
console.log(`P4 verifier log: ${logPath}`)
try {
  await logFile.writeFile(version)
  const [program, ...args] = p4Command
  await runSupervised(program, args, { cwd: root, env, logFd: logFile.fd, timeoutMs: 1_800_000, terminationGraceMs: 5_000 })
  await logFile.writeFile(`\n${p4Completion}\n`)
} finally {
  await logFile.close()
}
assertEvidenceTree(root, sourceTree)
const log = await readFile(logPath)
assertP4Log(log, toolchain)
const receipt = {
  schemaVersion: 2, ownerId: p4Owner, platformId: p4Platform, catalog: p4Catalog,
  sourceTree, authoritySha256, command: p4Command, scopes: p4Scopes, logSha256: sha256(log),
}
const receiptPath = join(directory, 'receipt.json')
await writeFile(receiptPath, `${JSON.stringify(receipt, null, 2)}\n`, { flag: 'wx' })
console.log(`Verified P4 owner receipt: ${receiptPath}`)
