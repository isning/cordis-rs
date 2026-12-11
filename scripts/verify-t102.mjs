import fs from 'node:fs'
import {assertExactResult} from './exact-conformance-evidence.mjs'
import {spawnSync} from 'node:child_process'
import {createHash} from 'node:crypto'
import {installSupervisorSignalHandlers, runSupervised} from './t107-process-supervisor.mjs'

const directory = process.env.T102_EVIDENCE_DIR ?? 'target/production/T102'
const logPath = `${directory}/focused.log`
const receiptPath = `${directory}/receipt.json`
let sourceRevision = 'unresolved'
let assertions
const cases = [
  {phase: 'harness', test: 'boundaries_retain_early_release_and_arrival'},
  {phase: 'prepare', test: 'prepare_losing_to_dispose_cannot_enter_lifecycle'},
  {phase: 'callback', test: 'precommit_callback_losing_to_dispose_cannot_publish'},
  {phase: 'commit', test: 'committed_update_serializes_dispose_at_core_commit'},
  {phase: 'cleanup', test: 'cleanup_barrier_joins_dispose_and_runs_once'},
]
const terminalFacts = [
  'stage=prepare terminal=Disposed candidate=refused services=0 ordinary_fibers=0',
  'stage=callback terminal=Disposed admission=lost stale_publication=inactive_context services=0 ordinary_fibers=0',
  'stage=commit terminal=Disposed commit=serialized services=0 ordinary_fibers=0',
  'stage=cleanup terminal=Disposed cleanup=1 services=0 ordinary_fibers=0',
]
let selectedCases = cases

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
    ticket: 'T102',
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
  if (process.env.T102_START_PHASE) {
    const startIndex = cases.findIndex(item => item.phase === process.env.T102_START_PHASE)
    if (startIndex < 0) throw new Error(`unknown T102_START_PHASE: ${process.env.T102_START_PHASE}`)
    selectedCases = cases.slice(startIndex)
  }
  const revision = spawnSync('git', ['rev-parse', 'HEAD'], {encoding: 'utf8'})
  if (revision.status !== 0 || !/^[0-9a-f]{40}\n?$/.test(revision.stdout)) {
    throw new Error('cannot resolve source revision')
  }
  sourceRevision = revision.stdout.trim()
  const plan = JSON.parse(fs.readFileSync(process.env.T102_PLAN_PATH ?? 'docs/production/dependency-plan.json'))
  const ticket = plan.tickets.find(ticket => ticket.ticket === 'T102')
  if (!ticket?.validationAssertions?.length) throw new Error('production plan has no T102 assertions')
  assertions = new Map(ticket.validationAssertions.map(assertion => [assertion.id, assertion]))
  if (!process.env.T102_SKIP_SELF_TEST) {
    activePhase = 'failure-receipt-self-test'
    await runSupervised(process.execPath, ['scripts/test-t102-failure-receipt.mjs'], {
      logFd, timeoutMs: 30_000, terminationGraceMs: 15_000,
    })
  }
  for (const item of selectedCases) {
    activePhase = item.phase
    if (process.env.T102_HOLD_PHASE === item.phase) {
      const ready = process.env.T102_SIGNAL_READY_FILE
      if (!ready) throw new Error('T102_SIGNAL_READY_FILE is required with T102_HOLD_PHASE')
      await runSupervised(process.execPath, [
        '-e',
        'require("node:fs").writeFileSync(process.argv[1], "ready"); setInterval(() => {}, 1000)',
        ready,
      ], {logFd, timeoutMs: 180_000, terminationGraceMs: 5_000})
    }
    if (process.env.T102_INJECT_FAILURE_PHASE === item.phase) {
      const error = new Error(`injected T102 failure at ${item.phase}`)
      error.terminal = 'injected-before-command'
      throw error
    }
    const outputStart = fs.fstatSync(logFd).size
    await runSupervised('cargo', [
      'test', '--locked', '-p', 'cordis-core', '--test', 'race_barrier_harness', item.test,
      '--', '--exact', '--show-output', '--test-threads=1',
    ], {logFd, timeoutMs: 180_000, terminationGraceMs: 5_000})
    const output = fs.readFileSync(logPath).subarray(outputStart).toString()
    assertExactResult(output, item.test)
    const fact = terminalFacts[cases.indexOf(item) - 1]
    if (fact && !output.split(/\r?\n/).includes(fact)) throw new Error(`missing terminal fact: ${fact}`)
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
  if (process.env.T102_SKIP_SELF_TEST) throw new Error('failure-receipt self-test bypass cannot publish passing evidence')
  if (selectedCases.length !== cases.length) throw new Error('partial replay cannot publish passing evidence')
  const logSha256 = createHash('sha256').update(log).digest('hex')
  const evidence = {
    'T102/A1/d6927370e2c1': cases.slice(1).map(item => item.test).join(', '),
    'T102/A2/86c6b6bb3e6d': cases.slice(2).map(item => item.test).join(', '),
    'T102/A3/c4290192eee1': 'verify-t102 per-phase supervised result and terminal facts',
  }
  fs.writeFileSync(receiptPath, `${JSON.stringify({
    schemaVersion: 1,
    ticket: 'T102',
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
