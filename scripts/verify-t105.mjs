import fs from 'node:fs'
import {assertExactResult} from './exact-conformance-evidence.mjs'
import {spawnSync} from 'node:child_process'
import {createHash} from 'node:crypto'
import {installSupervisorSignalHandlers, runSupervised} from './t107-process-supervisor.mjs'

const directory = process.env.T105_EVIDENCE_DIR ?? 'target/production/T105'
const logPath = `${directory}/focused.log`
const receiptPath = `${directory}/receipt.json`
let sourceRevision = 'unresolved'
let assertions
const cases = [{phase: 'drift', test: 't105_provider_drift_rejects_old_settlement', package: 'cordis-executor', suite: 'portable_service'}]
cases.push({phase: 'settlement', test: 'service::portable_admission_tests::t105_provider_drift_preserves_accepted_settlement', package: 'cordis-core'})
const terminalFacts = ['operation=settlement old=105 replacement=205 stale=StaleOccurrence cleanup=1 services=0 ordinary_fibers=0', 'operation=drift drop_ready_at_dispose_return=true stale=StaleOccurrence cleanup=1 replacement=success services=0 ordinary_fibers=0']
let selectedCases = cases
const skipSelfTest = process.env.T105_SKIP_SELF_TEST === '1'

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
    ticket: 'T105',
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
  if (process.env.T105_START_PHASE) {
    const startIndex = cases.findIndex(item => item.phase === process.env.T105_START_PHASE)
    if (startIndex < 0) throw new Error(`unknown T105_START_PHASE: ${process.env.T105_START_PHASE}`)
    selectedCases = cases.slice(startIndex)
  }
  const revision = spawnSync('git', ['rev-parse', 'HEAD'], {encoding: 'utf8'})
  if (revision.status !== 0 || !/^[0-9a-f]{40}\n?$/.test(revision.stdout)) {
    throw new Error('cannot resolve source revision')
  }
  sourceRevision = revision.stdout.trim()
  const plan = JSON.parse(fs.readFileSync(process.env.T105_PLAN_PATH ?? 'docs/production/dependency-plan.json'))
  const ticket = plan.tickets.find(ticket => ticket.ticket === 'T105')
  if (!ticket?.validationAssertions?.length) throw new Error('production plan has no T105 assertions')
  assertions = new Map(ticket.validationAssertions.map(assertion => [assertion.id, assertion]))
  if (!skipSelfTest) {
    activePhase = 'failure-receipt-self-test'
    await runSupervised(process.execPath, ['scripts/test-t105-failure-receipt.mjs'], {
      logFd, timeoutMs: 30_000, terminationGraceMs: 15_000,
    })
  }
  for (const item of selectedCases) {
    activePhase = item.phase
    if (process.env.T105_HOLD_PHASE === item.phase) {
      const ready = process.env.T105_SIGNAL_READY_FILE
      if (!ready) throw new Error('T105_SIGNAL_READY_FILE is required with T105_HOLD_PHASE')
      await runSupervised(process.execPath, [
        '-e',
        'require("node:fs").writeFileSync(process.argv[1], "ready"); setInterval(() => {}, 1000)',
        ready,
      ], {logFd, timeoutMs: 180_000, terminationGraceMs: 5_000})
    }
    if (process.env.T105_INJECT_FAILURE_PHASE === item.phase) {
      const error = new Error(`injected T105 failure at ${item.phase}`)
      error.terminal = 'injected-before-command'
      throw error
    }
    const outputStart = fs.fstatSync(logFd).size
    await runSupervised('cargo', [
      'test', '--locked', '-p', item.package, '--features', item.suite ? 'experimental-foreign' : 'internal-api,experimental-foreign', ...(item.suite ? ['--test', item.suite] : ['--lib']), item.test,
      '--', '--exact', '--show-output', '--test-threads=1',
    ], {logFd, timeoutMs: 180_000, terminationGraceMs: 5_000})
    assertExactResult(fs.readFileSync(logPath).subarray(outputStart).toString(), item.test)
  }
  activePhase = 'adjacent-portable-admission'
  await runSupervised('cargo', ['test', '--locked', '-p', 'cordis-core', '--features', 'internal-api,experimental-foreign', '--lib', 'portable_admission_tests', '--', '--test-threads=1'], {logFd, timeoutMs: 180_000, terminationGraceMs: 5_000})
  activePhase = 'adjacent-portable-service'
  await runSupervised('cargo', [
    'test', '--locked', '-p', 'cordis-executor', '--features', 'experimental-foreign', '--test', 'portable_service', '--', '--test-threads=1',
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
  for (const fact of terminalFacts) {
    if (!log.includes(fact)) throw new Error(`missing terminal fact: ${fact}`)
  }
  const logSha256 = createHash('sha256').update(log).digest('hex')
  const evidence = {
    'T105/A1/cd09c1ec0287': cases.map(item => item.test).join(', '),
    'T105/A2/86c6b6bb3e6d': `${cases.map(item => item.test).join(', ')}; portable_service`,
    'T105/A3/c4290192eee1': 'verify-t105 per-phase supervised result and terminal facts',
  }
  fs.writeFileSync(receiptPath, `${JSON.stringify({
    schemaVersion: 1,
    ticket: 'T105',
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
