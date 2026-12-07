import fs from 'node:fs'
import {assertExactResult} from './exact-conformance-evidence.mjs'
import {terminalFacts, validateFacts} from './t106-evidence.mjs'
import {spawnSync} from 'node:child_process'
import {createHash, randomUUID} from 'node:crypto'
import {installSupervisorSignalHandlers, runSupervised} from './t107-process-supervisor.mjs'

// Mutation flags must never leak into ordinary evidence commands.
for (const key of Object.keys(process.env)) {
  if (key.startsWith('T106_MUTATE_')) delete process.env[key]
}
const directory = process.env.T106_EVIDENCE_DIR ?? 'target/production/T106'
const logPath = `${directory}/focused.log`
const receiptPath = `${directory}/receipt.json`
let sourceRevision = 'unresolved'
let assertions
const cases = [
  {phase: 'overlap-removal', test: 'events::dispatch::t106_overlap_tests::removal_and_cleanup_overlap_at_the_committed_store_boundary', package: 'cordis-core', lib: true},
  {phase: 'overlap-registration', test: 'events::dispatch::t106_overlap_tests::registration_and_close_overlap_around_gated_admission', package: 'cordis-core', lib: true},
  {'phase': 'update', 'test': 'remove_before_snapshot_claim_skips_but_claim_before_remove_finishes_owned_work', 'package': 'cordis-core', 'suite': 'event_occurrences'}, {'phase': 'restart', 'test': 'concurrent_once_losses_are_neutral_for_responder_mapper_and_around', 'package': 'cordis-core', 'suite': 'event_occurrences'}, {'phase': 'dispose', 'test': 'manual_remove_and_generation_cleanup_arbitrate_one_exact_unregister', 'package': 'cordis-core', 'suite': 'event_occurrences'}, {'phase': 'era', 'test': 't106_nested_once_waterfall_consumes_each_continuation_once', 'package': 'cordis-core', 'suite': 'event_occurrences'}]
cases.push(...['remove_wins_against_an_unreached_once_snapshot', 'closing_first_refuses_registration_without_a_listener_trace', 'registration_racing_generation_close_never_strands_an_occurrence'].map(test => ({phase: test, test, package: 'cordis-core', suite: 'event_occurrences'})))
let selectedCases = cases
const skipSelfTest = process.env.T106_SKIP_SELF_TEST === '1'

fs.mkdirSync(directory, {recursive: true})
fs.rmSync(receiptPath, {force: true})
fs.rmSync(logPath, {force: true})
const logFd = fs.openSync(logPath, 'a')
let logOpen = true
let activePhase = 'startup'
let runFailure
let failureTerminal
const mutationTarget = 'crates/cordis-core/tests/t106_negative_generated.rs'
const mutationOwnerFile = `${mutationTarget}.owner`
let mutationOwner
function acquireMutationTarget() {
  const owner = `${process.pid}:${randomUUID()}`
  let descriptor
  try {
    descriptor = fs.openSync(mutationOwnerFile, 'wx', 0o600)
    fs.writeFileSync(descriptor, owner)
  } catch (error) {
    if (descriptor !== undefined) fs.closeSync(descriptor)
    throw new Error(`T106 mutation target is already owned: ${error.message}`)
  }
  fs.closeSync(descriptor)
  if (fs.existsSync(mutationTarget)) {
    fs.rmSync(mutationOwnerFile, {force: true})
    throw new Error('T106 mutation target pre-existed ownership acquisition')
  }
  mutationOwner = owner
  process.env.T106_MUTATION_OWNER = owner
}
// Only call after the supervised mutation group has drained. The child may
// have been killed before its own finally block could execute.
function cleanMutationTarget() {
  if (!mutationOwner) return
  if (!fs.existsSync(mutationOwnerFile) ||
      fs.readFileSync(mutationOwnerFile, 'utf8') !== mutationOwner) {
    throw new Error('T106 mutation target ownership was lost; refusing cleanup')
  }
  fs.rmSync(mutationTarget, {force: true})
  fs.rmSync(mutationOwnerFile)
  delete process.env.T106_MUTATION_OWNER
  mutationOwner = undefined
}
function writeFailure(phase, terminal, diagnostic) {
  if (logOpen) fs.fsyncSync(logFd)
  const log = fs.readFileSync(logPath)
  fs.writeFileSync(receiptPath, `${JSON.stringify({
    schemaVersion: 1,
    ticket: 'T106',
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
  if (terminal === 'interrupted-process-groups-drained') cleanMutationTarget()
  writeFailure(activePhase, terminal, `runner received ${signal}`)
})
try {
  activePhase = 'startup'
  if (process.env.T106_START_PHASE) {
    const startIndex = cases.findIndex(item => item.phase === process.env.T106_START_PHASE)
    if (startIndex < 0 && process.env.T106_START_PHASE !== 'mutation-controls') throw new Error(`unknown T106_START_PHASE: ${process.env.T106_START_PHASE}`)
    selectedCases = startIndex < 0 ? [] : cases.slice(startIndex)
  }
  const revision = spawnSync('git', ['rev-parse', 'HEAD'], {encoding: 'utf8'})
  if (revision.status !== 0 || !/^[0-9a-f]{40}\n?$/.test(revision.stdout)) {
    throw new Error('cannot resolve source revision')
  }
  sourceRevision = revision.stdout.trim()
  const plan = JSON.parse(fs.readFileSync(process.env.T106_PLAN_PATH ?? 'docs/production/dependency-plan.json'))
  const ticket = plan.tickets.find(ticket => ticket.ticket === 'T106')
  if (!ticket?.validationAssertions?.length) throw new Error('production plan has no T106 assertions')
  assertions = new Map(ticket.validationAssertions.map(assertion => [assertion.id, assertion]))
  if (!skipSelfTest) {
    activePhase = 'failure-receipt-self-test'
    await runSupervised(process.execPath, ['scripts/test-t106-failure-receipt.mjs'], {
      logFd, timeoutMs: 30_000, terminationGraceMs: 15_000,
    })
  }
  for (const item of selectedCases) {
    activePhase = item.phase
    if (process.env.T106_HOLD_PHASE === item.phase) {
      const ready = process.env.T106_SIGNAL_READY_FILE
      if (!ready) throw new Error('T106_SIGNAL_READY_FILE is required with T106_HOLD_PHASE')
      await runSupervised(process.execPath, [
        '-e',
        'require("node:fs").writeFileSync(process.argv[1], "ready"); setInterval(() => {}, 1000)',
        ready,
      ], {logFd, timeoutMs: 180_000, terminationGraceMs: 5_000})
    }
    if (process.env.T106_INJECT_FAILURE_PHASE === item.phase) {
      const error = new Error(`injected T106 failure at ${item.phase}`)
      error.terminal = 'injected-before-command'
      throw error
    }
    const target = item.lib ? ['--lib'] : ['--test', item.suite]
    const outputStart = fs.fstatSync(logFd).size
    await runSupervised('cargo', [
      'test', '--offline', '--locked', '-p', item.package, '--features', 'internal-api', ...target, item.test,
      '--', '--exact', '--show-output', '--test-threads=1',
    ], {logFd, timeoutMs: 180_000, terminationGraceMs: 5_000})
    assertExactResult(fs.readFileSync(logPath).subarray(outputStart).toString(), item.test)
  }
  activePhase = 'mutation-controls'
  acquireMutationTarget()
  try {
    await runSupervised(process.execPath, ['scripts/test-t106-mutations.mjs'], {logFd, timeoutMs: 180_000, terminationGraceMs: 5_000})
  } catch (error) {
    if (error.terminal !== 'process-group-cleanup-failed') cleanMutationTarget()
    throw error
  }
  cleanMutationTarget()
  activePhase = 'adjacent-lifecycle'
  await runSupervised('cargo', [
    'test', '--offline', '--locked', '-p', 'cordis-core', '--test', 'lifecycle_barriers', '--test',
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
  if (selectedCases.length !== cases.length) {
    throw new Error('partial replay cannot publish passing evidence')
  }
  validateFacts(log)
  const logSha256 = createHash('sha256').update(log).digest('hex')
  const evidence = {
    'T106/A1/c646ff33f0fc': cases.map(item => item.test).join(', '),
    'T106/A2/86c6b6bb3e6d': `${cases.map(item => item.test).join(', ')}; lifecycle_barriers; generation_ownership`,
    'T106/A3/c4290192eee1': 'verify-t106 per-phase supervised result and terminal facts',
  }
  fs.writeFileSync(receiptPath, `${JSON.stringify({
    schemaVersion: 1,
    ticket: 'T106',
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
