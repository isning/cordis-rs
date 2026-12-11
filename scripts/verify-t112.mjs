import fs from 'node:fs'
import assert from 'node:assert/strict'
import {createHash} from 'node:crypto'
import {execFileSync, spawnSync} from 'node:child_process'
import {assertExactResult} from './exact-conformance-evidence.mjs'
import {runSupervised, installSupervisorSignalHandlers} from './t107-process-supervisor.mjs'
const hash = value => createHash('sha256').update(value).digest('hex')
const owners = [
  ['effects', 't112_observer_failure_lifecycle_matrix'],
  ['runtime_observation_delivery', 'blocked_observers_run_in_parallel_without_delaying_source_and_keep_attribution'],
  ['lib', 'contained::t112_host_diagnostic_write_failure_must_not_escape'],
  ['lib', 'observation::tests::t112_observer_failures_preserve_exact_lifecycle_publication_ledger'],
]
const mutations = [
  ['lib', 'contained::t112_mutation_diagnostic_escape_is_killed'],
  ['lib', 'fiber::t112_mutation_tests::t112_mutation_stopping_after_first_cleanup_is_killed'],
]
const requiredInputs = [
  'scripts/verify-t112.mjs',
  'scripts/t107-process-supervisor.mjs',
  'scripts/exact-conformance-evidence.mjs',
  'docs/prototypes/t112-observer-diagnostic-isolation.md',
  'crates/cordis-core/tests/effects.rs',
  'crates/cordis-core/tests/runtime_observation_delivery.rs',
  'crates/cordis-core/src/contained.rs',
  'crates/cordis-core/src/observation.rs',
  'crates/cordis-core/src/fiber/mod.rs',
]
const dir = process.env.T112_EVIDENCE_DIR ?? 'target/production/T112'
const receiptPath = `${dir}/receipt.json`
const assertionIds = ['T112/A1/850dce168835', 'T112/A2/86c6b6bb3e6d', 'T112/A3/c4290192eee1']
function assertionLog(r) {
  return [...r.owners, ...r.mutations].map(run =>
    `=== ${run.suite}/${run.test} (${run.terminal}) ===\n${fs.readFileSync(run.log, 'utf8')}`).join('\n')
}
function planAssertions(r) {
  const logPath = `${dir}/owners.log`
  const ownerTest = [...r.owners, ...r.mutations].map(run => `${run.suite}/${run.test}`).join(', ')
  const logSha256 = hash(assertionLog(r))
  return assertionIds.map(id => ({id, status:'pass', ownerTest, logPath, logSha256}))
}
function validateRun(run, shouldPanic) {
  assert.equal(run.terminal, 'command-exited-zero-descendants-drained')
  const log = fs.readFileSync(run.log, 'utf8')
  assert.equal(hash(log), run.logHash)
  assertExactResult(log, run.test, { shouldPanic })
}
export function validate(r) {
  assert.equal(r.schemaVersion, 1)
  assert.equal(r.ticket, 'T112')
  assert.equal(r.status, 'pass')
  assert.equal(r.terminal, 'completed-descendants-drained')
  assert.equal(r.sourceRevision, execFileSync('git', ['rev-parse', 'HEAD'], {encoding:'utf8'}).trim())
  assert.deepEqual(r.owners.map(x => [x.suite, x.test]), owners)
  assert.deepEqual(r.mutations.map(x => [x.suite, x.test]), mutations)
  for (const run of r.owners) validateRun(run, false)
  for (const run of r.mutations) validateRun(run, true)
  assert.deepEqual(Object.keys(r.inputs).sort(), [...requiredInputs].sort())
  for (const path of requiredInputs) assert.equal(hash(fs.readFileSync(path)), r.inputs[path])
  assert.deepEqual(r.assertions, planAssertions(r))
  assert.equal(fs.readFileSync(`${dir}/owners.log`, 'utf8'), assertionLog(r))
}
if (process.argv[2] === '--validate') validate(JSON.parse(fs.readFileSync(receiptPath)))
else if (process.argv[2] === '--self-test') {
  const r = JSON.parse(fs.readFileSync(receiptPath))
  validate(r)
  for (const edit of [x => x.owners.pop(), x => { x.owners[0] = x.owners[1] }, x => { x.owners[0].terminal = 'unknown' }, x => x.mutations.pop(), x => { delete x.inputs[requiredInputs[0]] }, x => { x.terminal = 'unknown' }]) {
    const decoy = structuredClone(r); edit(decoy); assert.throws(() => validate(decoy))
  }
  for (const schemaVersion of [undefined, 0, 2]) {
    assert.throws(() => validate({
      ...r, schemaVersion, assertions: assertionIds,
    }))
  }
  const failureDir = 'target/t112-failure-self-test'
  fs.mkdirSync(failureDir, {recursive:true})
  fs.writeFileSync(`${failureDir}/receipt.json`, JSON.stringify({ticket:'T112',status:'pass'}))
  const failed = spawnSync(process.execPath, [new URL(import.meta.url).pathname], {env:{...process.env,T112_EVIDENCE_DIR:failureDir,T112_INJECT_FAILURE:'1'}})
  assert.equal(failed.status, 1)
  const failure = JSON.parse(fs.readFileSync(`${failureDir}/receipt.json`))
  assert.equal(failure.status, 'fail')
  assert.equal(failure.failurePhase, 'startup')
  assert.equal(failure.terminal, 'validation-failed')
} else {
  fs.mkdirSync(dir, {recursive:true})
  if (fs.existsSync(receiptPath)) fs.unlinkSync(receiptPath)
  const r = {ticket:'T112', status:'fail', phase:'startup', sourceRevision:execFileSync('git', ['rev-parse', 'HEAD'], {encoding:'utf8'}).trim(), assertions:[...assertionIds], inputs:{}, owners:[], mutations:[]}
  for (const path of requiredInputs) r.inputs[path] = hash(fs.readFileSync(path))
  const save = () => fs.writeFileSync(receiptPath, JSON.stringify(r,null,2)+'\n')
  installSupervisorSignalHandlers(({signal,terminal}) => { r.failurePhase = r.phase; r.terminal = terminal; r.signal = signal; save() })
  try {
    if (process.env.T112_INJECT_FAILURE) throw new Error('injected startup failure')
    for (const [kind, inventory] of [['owners', owners], ['mutations', mutations]]) for (const [suite,test] of inventory) {
      r.phase = test
      const log = `${dir}/${suite}-${test.replaceAll(/[^a-zA-Z0-9_-]/g, '_')}.log`, fd = fs.openSync(log,'w')
      try { await runSupervised('cargo',['test','--offline','--locked','-p','cordis-core',...(suite === 'lib' ? ['--lib'] : ['--test',suite]),test,'--','--exact'],{logFd:fd,timeoutMs:180000,terminationGraceMs:1000}) }
      finally { fs.closeSync(fd) }
      r[kind].push({suite,test,log,logHash:hash(fs.readFileSync(log)),terminal:'command-exited-zero-descendants-drained'})
    }
    r.phase = 'evidence-validation'
    r.status = 'pass'
    r.terminal = 'completed-descendants-drained'
    r.schemaVersion = 1
    fs.writeFileSync(`${dir}/owners.log`, assertionLog(r))
    r.assertions = planAssertions(r)
    validate(r)
  } catch (error) { r.status='fail'; r.failurePhase=r.phase; r.terminal=error.terminal ?? 'validation-failed'; r.failure=String(error); process.exitCode=1 }
  save()
}
