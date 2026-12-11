import fs from 'node:fs'
import {assertExactResult} from './exact-conformance-evidence.mjs'
import {spawnSync} from 'node:child_process'
import {createHash} from 'node:crypto'
import {installSupervisorSignalHandlers, runSupervised} from './t107-process-supervisor.mjs'

const directory = process.env.T104_EVIDENCE_DIR ?? 'target/production/T104'
const logPath = `${directory}/focused.log`
const receiptPath = `${directory}/receipt.json`
let sourceRevision = 'unresolved'
let assertions
const cases = [{'phase': 'update', 'test': 'update_rejects_late_generation_publication', 'package': 'cordis-core', 'suite': 't104_generation_races'}, {'phase': 'restart', 'test': 'restart_rejects_late_generation_publication', 'package': 'cordis-core', 'suite': 't104_generation_races'}, {'phase': 'dispose', 'test': 'dispose_rejects_late_generation_publication', 'package': 'cordis-core', 'suite': 't104_generation_races'}, {'phase': 'era', 'test': 'era_rejects_late_generation_publication', 'package': 'cordis-core', 'suite': 't104_generation_races'}]
const terminalFacts = ['operation=update stale=StaleForeignGeneration cleanup=1 replacement=published services=0 ordinary_fibers=0', 'operation=restart stale=StaleForeignGeneration cleanup=1 replacement=published services=0 ordinary_fibers=0', 'operation=dispose stale=StaleForeignGeneration cleanup=1 replacement=none services=0 ordinary_fibers=0', 'operation=era stale=StaleForeignGeneration cleanup=1 replacement=published services=0 ordinary_fibers=0']
let selectedCases = cases
const skipSelfTest = process.env.T104_SKIP_SELF_TEST === '1'

fs.mkdirSync(directory, {recursive: true})
fs.rmSync(receiptPath, {force: true})
fs.rmSync(logPath, {force: true})
const logFd = fs.openSync(logPath, 'a')
let logOpen = true
let activePhase = 'startup'
let runFailure
let failureTerminal
function writeFailure(phase, terminal, diagnostic) {
  if (logOpen) fs.fsyncSync(logFd)
  const log = fs.readFileSync(logPath)
  fs.writeFileSync(receiptPath, `${JSON.stringify({
    schemaVersion: 1,
    ticket: 'T104',
    status: 'fail',
    sourceRevision,
    failure: {
      phase,
      terminal,
      diagnostic,
      logPath,
      logSha256: createHash('sha256').update(log).digest('hex'),
    },
  }, null, 2)}\n`)
}
installSupervisorSignalHandlers(async ({signal, terminal}) => {
  writeFailure(activePhase, terminal, `runner received ${signal}`)
})
try {
  activePhase = 'startup'
  if (process.env.T104_START_PHASE) {
    const startIndex = cases.findIndex(item => item.phase === process.env.T104_START_PHASE)
    if (startIndex < 0) throw new Error(`unknown T104_START_PHASE: ${process.env.T104_START_PHASE}`)
    selectedCases = cases.slice(startIndex)
  }
  const revision = spawnSync('git', ['rev-parse', 'HEAD'], {encoding: 'utf8'})
  if (revision.status !== 0 || !/^[0-9a-f]{40}\n?$/.test(revision.stdout)) {
    throw new Error('cannot resolve source revision')
  }
  sourceRevision = revision.stdout.trim()
  const plan = JSON.parse(fs.readFileSync(process.env.T104_PLAN_PATH ?? 'docs/production/dependency-plan.json'))
  const ticket = plan.tickets.find(ticket => ticket.ticket === 'T104')
  if (!ticket?.validationAssertions?.length) throw new Error('production plan has no T104 assertions')
  assertions = new Map(ticket.validationAssertions.map(assertion => [assertion.id, assertion]))
  if (!skipSelfTest) {
    activePhase = 'failure-receipt-self-test'
    await runSupervised(process.execPath, ['scripts/test-t104-failure-receipt.mjs'], {
      logFd, timeoutMs: 30_000, terminationGraceMs: 15_000,
    })
  }
  for (const item of selectedCases) {
    activePhase = item.phase
    if (process.env.T104_HOLD_PHASE === item.phase) {
      const ready = process.env.T104_SIGNAL_READY_FILE
      if (!ready) throw new Error('T104_SIGNAL_READY_FILE is required with T104_HOLD_PHASE')
      await runSupervised(process.execPath, [
        '-e',
        'require("node:fs").writeFileSync(process.argv[1], "ready"); setInterval(() => {}, 1000)',
        ready,
      ], {logFd, timeoutMs: 180_000, terminationGraceMs: 5_000})
    }
    if (process.env.T104_INJECT_FAILURE_PHASE === item.phase) {
      const error = new Error(`injected T104 failure at ${item.phase}`)
      error.terminal = 'injected-before-command'
      throw error
    }
    const outputStart = fs.fstatSync(logFd).size
    await runSupervised('cargo', [
      'test', '--locked', '-p', item.package, '--features', 'internal-api', '--test', item.suite, item.test,
      '--', '--exact', '--show-output', '--test-threads=1',
    ], {logFd, timeoutMs: 180_000, terminationGraceMs: 5_000})
    const output = fs.readFileSync(logPath).subarray(outputStart).toString()
    assertExactResult(output, item.test)
    const fact = terminalFacts[cases.indexOf(item)]
    if (!output.split(/\r?\n/).includes(fact)) throw new Error(`missing terminal fact: ${fact}`)
  }
  activePhase = 'adjacent-lifecycle'
  await runSupervised('cargo', [
    'test', '--locked', '-p', 'cordis-core', '--test', 'lifecycle_barriers', '--test',
    'generation_ownership', '--', '--test-threads=1',
  ], {logFd, timeoutMs: 180_000, terminationGraceMs: 5_000})
} catch (error) {
  runFailure = error
  failureTerminal = error.terminal ?? 'runner-error-no-child-process'
} finally {
  fs.closeSync(logFd)
  logOpen = false
}

const log = fs.readFileSync(logPath, 'utf8')
try {
  if (runFailure) throw runFailure
  activePhase = 'evidence-validation'
  if (skipSelfTest) {
    throw new Error('failure-receipt self-test bypass cannot publish passing evidence')
  }
  if (selectedCases.length !== cases.length) throw new Error('partial replay cannot publish passing evidence')
  const logSha256 = createHash('sha256').update(log).digest('hex')
  const evidence = {
    'T104/A1/875ecc8e57c0': cases.map(item => item.test).join(', '),
    'T104/A2/86c6b6bb3e6d': `${cases.map(item => item.test).join(', ')}; lifecycle_barriers; generation_ownership`,
    'T104/A3/c4290192eee1': 'verify-t104 per-phase supervised result and terminal facts',
  }
  fs.writeFileSync(receiptPath, `${JSON.stringify({
    schemaVersion: 1,
    ticket: 'T104',
    status: 'pass',
    sourceRevision,
    terminalFacts,
    assertions: [...assertions.keys()].map(id => ({
      id,
      status: 'pass',
      ownerTest: evidence[id],
      logPath,
      logSha256,
    })),
  }, null, 2)}\n`)
} catch (error) {
  writeFailure(
    activePhase,
    runFailure ? failureTerminal : 'completed-with-invalid-evidence',
    error.message,
  )
  throw error
}
