import fs from 'node:fs'
import {assertExactResult} from './exact-conformance-evidence.mjs'
import {spawnSync} from 'node:child_process'
import {createHash} from 'node:crypto'
import {installSupervisorSignalHandlers, runSupervised} from './t107-process-supervisor.mjs'

const directory = process.env.T103_EVIDENCE_DIR ?? 'target/production/T103'
const logPath = `${directory}/focused.log`
const receiptPath = `${directory}/receipt.json`
let sourceRevision = 'unresolved'
let assertions
const cases = [
  {phase: 'prepare', test: 'cancelled_prepare_caller_never_admits_candidate', package: 'cordis-core', suite: 'race_barrier_harness'},
  {phase: 'instantiate-before-allocation', test: 'cancellation_before_allocation_publishes_nothing_and_needs_no_close', package: 'cordis-executor', suite: 'pre_delivery_cancellation'},
  {phase: 'instantiate', test: 'cancellation_after_allocation_before_delivery_releases_exactly_once', package: 'cordis-executor', suite: 'pre_delivery_cancellation'},
  {phase: 'apply', test: 'caller_cancellation_after_delivery_still_closes_once_and_unlinks', package: 'cordis-executor', suite: 'post_delivery_cancellation'},
]
const terminalFacts = [
 'stage=prepare cancellation=caller candidate=dropped apply=0 services=0 ordinary_fibers=0',
 'stage=instantiate-before-allocation terminal=zero publication=none cancel=zero close=zero',
 'stage=instantiate terminal=zero cancel=once close=zero',
 'stage=apply terminal=zero cancel=zero close=once',
]
let selectedCases = cases
const skipSelfTest = process.env.T103_SKIP_SELF_TEST === '1'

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
    ticket: 'T103',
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
  if (process.env.T103_START_PHASE) {
    const startIndex = cases.findIndex(item => item.phase === process.env.T103_START_PHASE)
    if (startIndex < 0) throw new Error(`unknown T103_START_PHASE: ${process.env.T103_START_PHASE}`)
    selectedCases = cases.slice(startIndex)
  }
  const revision = spawnSync('git', ['rev-parse', 'HEAD'], {encoding: 'utf8'})
  if (revision.status !== 0 || !/^[0-9a-f]{40}\n?$/.test(revision.stdout)) {
    throw new Error('cannot resolve source revision')
  }
  sourceRevision = revision.stdout.trim()
  const plan = JSON.parse(fs.readFileSync(process.env.T103_PLAN_PATH ?? 'docs/production/dependency-plan.json'))
  const ticket = plan.tickets.find(ticket => ticket.ticket === 'T103')
  if (!ticket?.validationAssertions?.length) throw new Error('production plan has no T103 assertions')
  assertions = new Map(ticket.validationAssertions.map(assertion => [assertion.id, assertion]))
  if (!skipSelfTest) {
    activePhase = 'failure-receipt-self-test'
    await runSupervised(process.execPath, ['scripts/test-t103-failure-receipt.mjs'], {
      logFd, timeoutMs: 30_000, terminationGraceMs: 15_000,
    })
  }
  for (const item of selectedCases) {
    activePhase = item.phase
    if (process.env.T103_HOLD_PHASE === item.phase) {
      const ready = process.env.T103_SIGNAL_READY_FILE
      if (!ready) throw new Error('T103_SIGNAL_READY_FILE is required with T103_HOLD_PHASE')
      await runSupervised(process.execPath, [
        '-e',
        'require("node:fs").writeFileSync(process.argv[1], "ready"); setInterval(() => {}, 1000)',
        ready,
      ], {logFd, timeoutMs: 180_000, terminationGraceMs: 5_000})
    }
    if (process.env.T103_INJECT_FAILURE_PHASE === item.phase) {
      const error = new Error(`injected T103 failure at ${item.phase}`)
      error.terminal = 'injected-before-command'
      throw error
    }
    const outputStart = fs.fstatSync(logFd).size
    await runSupervised('cargo', [
      'test', '--locked', '-p', item.package, ...(item.package === 'cordis-executor' ? ['--features', 'experimental-foreign'] : []), '--test', item.suite, item.test,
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
    'T103/A1/88bcb8405e2f': cases.map(item => item.test).join(', '),
    'T103/A2/86c6b6bb3e6d': `${cases.map(item => item.test).join(', ')}; lifecycle_barriers; generation_ownership`,
    'T103/A3/c4290192eee1': 'verify-t103 per-phase supervised result and terminal facts',
  }
  fs.writeFileSync(receiptPath, `${JSON.stringify({
    schemaVersion: 1,
    ticket: 'T103',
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
