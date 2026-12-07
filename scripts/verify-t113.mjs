import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { mkdir, mkdtemp, open, readFile, rename, writeFile } from 'node:fs/promises'
import { join, resolve } from 'node:path'
import { installSupervisorSignalHandlers, runSupervised } from './t107-process-supervisor.mjs'

const root = resolve(import.meta.dirname, '..')
process.chdir(root)
if (process.argv.length !== 2) throw new Error('usage: node scripts/verify-t113.mjs')
const git = (...args) => execFileSync('git', args, { encoding: 'utf8' }).trim()
function evidenceTree() {
  if (git('status', '--porcelain', '--untracked-files=all').split('\n').some(line => line && line[1] !== ' ')) {
    throw new Error('T113 requires staged or committed inputs')
  }
  return git('write-tree')
}
const tree = evidenceTree()
const revision = git('rev-parse', 'HEAD')
const sha256 = bytes => createHash('sha256').update(bytes).digest('hex')
const plan = JSON.parse(await readFile('docs/production/dependency-plan.json', 'utf8'))
const ticket = plan.tickets.find(item => item.ticket === 'T113')
const compiler = execFileSync('rustc', ['-Vv'], { encoding: 'utf8' })
const toolchain = (await readFile('rust-toolchain.toml', 'utf8')).match(/^channel\s*=\s*"([^"]+)"/m)?.[1]
if (!toolchain || !compiler.split('\n').includes(`release: ${toolchain}`)) {
  throw new Error('T113 requires the repository toolchain')
}
for (const key of Object.keys(process.env)) {
  if (/^T(?:10[2-9]|11[0-2])_/.test(key)) throw new Error(`T113 refuses inherited ticket control: ${key}`)
}
await mkdir('target/production/T113', { recursive: true })
const directory = await mkdtemp('target/production/T113/run-')
console.log(`T113 evidence: ${directory}`)
installSupervisorSignalHandlers()
async function run(logPath, program, args) {
  const log = await open(logPath, 'ax')
  try {
    await runSupervised(program, args, { logFd: log.fd, timeoutMs: 900_000, terminationGraceMs: 5_000 })
  } finally {
    await log.close()
  }
  return readFile(logPath, 'utf8')
}
const prerequisiteLog = join(directory, 'prerequisites.json')
const prerequisites = []
for (const child of ticket.effectiveDependencies) {
  const number = child.slice(1)
  const execution = join(directory, `${child}.log`)
  await run(execution, process.execPath, [`scripts/verify-t${number}.mjs`])
  const receiptPath = `target/production/${child}/receipt.json`
  const validation = join(directory, `${child}-validation.log`)
  await run(validation, process.execPath, ['scripts/validate-ticket-evidence.mjs', child, receiptPath])
  const bytes = await readFile(receiptPath)
  const receipt = JSON.parse(bytes)
  if (receipt.sourceRevision !== revision) throw new Error(`T113 stale prerequisite revision: ${child}`)
  await writeFile(join(directory, `${child}-receipt.json`), bytes, { flag: 'wx' })
  prerequisites.push({ ticket: child, receiptPath, receiptSha256: sha256(bytes), execution, validation })
}
await writeFile(prerequisiteLog, JSON.stringify({ revision, tree, compiler, prerequisites }) + '\n', { flag: 'wx' })

const stressCommand = ['test', '--locked', '-p', 'cordis-wasm-prototype', '--features', 'test-support',
  '--test', 't097_v8_wasm_bidirectional', '--', '--test-threads=1', '--nocapture']
const v8Counters = ['v8Instances', 'v8Callbacks', 'v8Registrations', 'v8ForeignContexts', 'v8IsolateHandles', 'v8Threads']
const wasmCounters = ['stores', 'instances', 'futures', 'streams', 'handles', 'resources', 'waterfallSuspensions']
const stress = []
for (let cycle = 1; cycle <= 20; cycle++) {
  const logPath = join(directory, `stress-${cycle}.log`)
  const log = await run(logPath, 'cargo', stressCommand)
  const receipts = [...log.matchAll(/T097_RECEIPT=(\{.*\})$/gm)]
  if (!/^test result: ok\. 3 passed; 0 failed; 0 ignored;/m.test(log) || receipts.length !== 1) {
    throw new Error(`T113 cycle ${cycle} did not complete all owners with a unique receipt`)
  }
  const { terminal, loaderShutdowns, eventStore, forward, reverse } = JSON.parse(receipts[0][1])
  if (terminal.fibers !== 1 || terminal.services !== 0 || terminal.v8Actor !== 'closed'
      || !v8Counters.every(key => terminal[key] === 0)
      || !wasmCounters.every(key => terminal.wasm[key] === 0)
      || eventStore.terminalQuery !== 'miss'
      || forward.staleOccurrence !== 'portable:stale-occurrence'
      || reverse.staleOccurrence.kind !== 'staleOccurrence'
      || loaderShutdowns.length !== 13 || new Set(loaderShutdowns.map(row => row.occurrence)).size !== 13
      || !loaderShutdowns.every(row => row.claim === 'won' && row.finalState === 'disposed' && row.cleanupFailures === 0)) {
    throw new Error(`T113 cycle ${cycle} lacked exact terminal evidence`)
  }
  const outcomeSha256 = sha256(receipts[0][1])
  if (stress.length && outcomeSha256 !== stress[0].outcomeSha256) {
    throw new Error(`T113 cycle ${cycle} changed the structured outcome`)
  }
  stress.push({ cycle, logPath, logSha256: sha256(log), outcomeSha256 })
  console.log(`T113 mixed stress ${cycle}/20 passed`)
}
const stressLog = join(directory, 'stress.json')
await writeFile(stressLog, JSON.stringify({ revision, tree, stressCommand, stress }) + '\n', { flag: 'wx' })
if (evidenceTree() !== tree || git('rev-parse', 'HEAD') !== revision) throw new Error('T113 source changed during execution')
const report = join(directory, 'stage-report.md')
await writeFile(report, `# T113 hardening stage

Source revision \`${revision}\` and tree \`${tree}\`.

- T102–T112 executed and validated on this tree.
- Twenty fresh mixed V8/Wasm cycles each ran the three T097 interop and cancellation owners.
  The outcome agreed byte for byte across runs, with 13 distinct clean dispositions and zero tracked resident resources.
- Scope covers the deterministic barriers in the owners. A supervised timeout, stale publication,
  duplicate disposal, nonzero terminal counter or drifted receipt stops the stage.
- This run does not attest DSH business parity, repository gates or issue closure. Policy and budget
  acceptance clauses are superseded in the approved plan.
`, { flag: 'wx' })
const evidence = [
  [prerequisiteLog, 'T102–T112 focused owner verifiers'],
  [stressLog, 'T097 mixed terminal and cancellation owners, 20 repeated executions'],
  [report, 'T113 stage report and stop conditions'],
]
const assertions = await Promise.all(ticket.validationAssertions.map(async ({ id }, index) => {
  const [logPath, ownerTest] = evidence[index]
  return { id, ownerTest, status: 'pass', logPath, logSha256: sha256(await readFile(logPath)) }
}))
const receiptPath = join(directory, 'receipt.json')
await writeFile(receiptPath, JSON.stringify({
  schemaVersion: 1, ticket: ticket.ticket, status: 'pass', sourceRevision: revision, sourceTree: tree, assertions,
}, null, 2) + '\n', { flag: 'wx' })
execFileSync(process.execPath, ['scripts/validate-ticket-evidence.mjs', ticket.ticket, receiptPath], { stdio: 'inherit' })
const handoff = 'target/production/T113/receipt.json'
const pendingHandoff = join(directory, 'verified-receipt.pending')
await writeFile(pendingHandoff, await readFile(receiptPath), { flag: 'wx' })
await rename(pendingHandoff, handoff)
console.log(`T113 receipt: ${handoff} (run evidence: ${receiptPath})`)
