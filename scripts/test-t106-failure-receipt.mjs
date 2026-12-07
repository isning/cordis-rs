import {terminalFacts, mutationFacts, validateFacts} from './t106-evidence.mjs'
import fs from 'node:fs'
import {spawn, spawnSync} from 'node:child_process'
import {createHash, randomUUID} from 'node:crypto'
import {once} from 'node:events'

let activeVerifier
let activeVerifierExit
let shutdownPromise
for (const signal of ['SIGINT', 'SIGTERM']) {
  process.on(signal, () => {
    shutdownPromise ??= (async () => {
      if (activeVerifier) {
        activeVerifier.kill(signal)
        await activeVerifierExit
      }
      process.exit(128 + (signal === 'SIGINT' ? 2 : 15))
    })()
  })
}

const directory = 'target/production/T106/failure-self-test'
fs.mkdirSync(directory, {recursive: true})
const receiptPath = `${directory}/receipt.json`
fs.writeFileSync(receiptPath, '{"staleSuccess":true}\n')
const result = spawnSync(process.execPath, ['scripts/verify-t106.mjs'], {
  encoding: 'utf8',
  env: {
    ...process.env,
    T106_EVIDENCE_DIR: directory,
    T106_INJECT_FAILURE_PHASE: 'restart',
    T106_START_PHASE: 'restart',
    T106_SKIP_SELF_TEST: '1',
  },
})
if (result.status === 0) throw new Error('injected T106 failure unexpectedly passed')
const receipt = JSON.parse(fs.readFileSync(receiptPath))
if (receipt.staleSuccess || receipt.status !== 'fail') throw new Error('stale success receipt survived')
if (receipt.failure?.phase !== 'restart') throw new Error('failure receipt lost exact restart phase')
if (receipt.failure?.terminal !== 'injected-before-command') throw new Error('failure receipt lost exact injected terminal')
const log = fs.readFileSync(receipt.failure.logPath)
if (createHash('sha256').update(log).digest('hex') !== receipt.failure.logSha256) {
  throw new Error('failure receipt log digest mismatch')
}
console.log('PASS T106 stale receipt invalidation and exact failure phase/terminal')

const startupDirectory = 'target/production/T106/startup-failure-self-test'
const startupReceiptPath = `${startupDirectory}/receipt.json`
const malformedPlanPath = `${startupDirectory}/malformed-plan.json`
fs.mkdirSync(startupDirectory, {recursive: true})
fs.writeFileSync(startupReceiptPath, '{"staleSuccess":true}\n')
fs.writeFileSync(malformedPlanPath, '{')
const startupFailure = spawnSync(process.execPath, ['scripts/verify-t106.mjs'], {
  encoding: 'utf8',
  env: {
    ...process.env,
    T106_EVIDENCE_DIR: startupDirectory,
    T106_PLAN_PATH: malformedPlanPath,
    T106_SKIP_SELF_TEST: '1',
  },
})
if (startupFailure.status === 0) throw new Error('malformed T106 plan unexpectedly passed')
const startupReceipt = JSON.parse(fs.readFileSync(startupReceiptPath))
if (startupReceipt.staleSuccess || startupReceipt.status !== 'fail') {
  throw new Error('startup failure preserved stale success evidence')
}
if (startupReceipt.failure?.phase !== 'startup') throw new Error('startup failure lost exact phase')
if (startupReceipt.failure?.terminal !== 'runner-error-no-child-process') {
  throw new Error('startup failure lost exact no-child terminal')
}
console.log('PASS T106 startup failure invalidates stale receipt')

const invalidPhaseDirectory = 'target/production/T106/invalid-start-phase-self-test'
const invalidPhaseReceiptPath = `${invalidPhaseDirectory}/receipt.json`
fs.mkdirSync(invalidPhaseDirectory, {recursive: true})
fs.writeFileSync(invalidPhaseReceiptPath, '{"staleSuccess":true}\n')
fs.chmodSync(invalidPhaseReceiptPath, 0o444)
const invalidPhaseFailure = spawnSync(process.execPath, ['scripts/verify-t106.mjs'], {
  encoding: 'utf8',
  env: {
    ...process.env,
    T106_EVIDENCE_DIR: invalidPhaseDirectory,
    T106_START_PHASE: 'not-a-phase',
    T106_SKIP_SELF_TEST: '1',
  },
})
if (invalidPhaseFailure.status === 0) throw new Error('invalid T106 start phase unexpectedly passed')
const invalidPhaseReceipt = JSON.parse(fs.readFileSync(invalidPhaseReceiptPath))
if ((fs.statSync(invalidPhaseReceiptPath).mode & 0o777) === 0o444) {
  throw new Error('invalid start phase overwrote no receipt; stale read-only sentinel survived')
}
if (invalidPhaseReceipt.staleSuccess || invalidPhaseReceipt.status !== 'fail') {
  throw new Error('invalid start phase preserved stale success evidence')
}
if (invalidPhaseReceipt.failure?.phase !== 'startup') {
  throw new Error('invalid start phase lost exact startup phase')
}
if (invalidPhaseReceipt.failure?.terminal !== 'runner-error-no-child-process') {
  throw new Error('invalid start phase lost exact no-child terminal')
}
console.log('PASS T106 invalid start phase invalidates stale receipt')

const bypassDirectory = 'target/production/T106/self-test-bypass-self-test'
const bypassReceiptPath = `${bypassDirectory}/receipt.json`
fs.mkdirSync(bypassDirectory, {recursive: true})
fs.writeFileSync(bypassReceiptPath, '{"staleSuccess":true}\n')
const bypassFailure = spawnSync(process.execPath, ['scripts/verify-t106.mjs'], {
  encoding: 'utf8',
  env: {
    ...process.env,
    T106_EVIDENCE_DIR: bypassDirectory,
    T106_START_PHASE: 'era',
    T106_SKIP_SELF_TEST: '1',
  },
})
if (bypassFailure.status === 0) throw new Error('T106 self-test bypass unexpectedly published success')
const bypassReceipt = JSON.parse(fs.readFileSync(bypassReceiptPath))
if (bypassReceipt.staleSuccess || bypassReceipt.status !== 'fail') {
  throw new Error('self-test bypass preserved or published passing evidence')
}
if (bypassReceipt.failure?.phase !== 'evidence-validation') {
  throw new Error('self-test bypass lost exact evidence-validation phase')
}
if (bypassReceipt.failure?.terminal !== 'completed-with-invalid-evidence') {
  throw new Error('self-test bypass lost invalid-evidence terminal')
}
console.log('PASS T106 self-test bypass cannot publish passing evidence')

const signalDirectory = 'target/production/T106/interruption-self-test'
const signalReceiptPath = `${signalDirectory}/receipt.json`
const readyPath = `${signalDirectory}/ready`
fs.mkdirSync(signalDirectory, {recursive: true})
fs.writeFileSync(signalReceiptPath, '{"staleSuccess":true}\n')
fs.rmSync(readyPath, {force: true})
let readyTimer
let watcher
const ready = new Promise((resolve, reject) => {
  watcher = fs.watch(signalDirectory, (_event, filename) => {
    if (filename === 'ready' && fs.existsSync(readyPath)) resolve()
  })
  readyTimer = setTimeout(() => reject(new Error('interruption self-test did not become ready')), 10_000)
})
activeVerifier = spawn(process.execPath, ['scripts/verify-t106.mjs'], {
  stdio: 'ignore',
  env: {
    ...process.env,
    T106_EVIDENCE_DIR: signalDirectory,
    T106_HOLD_PHASE: 'restart',
    T106_START_PHASE: 'restart',
    T106_SIGNAL_READY_FILE: readyPath,
    T106_SKIP_SELF_TEST: '1',
  },
})
activeVerifierExit = once(activeVerifier, 'exit')
let readinessFailure
try {
  await ready
} catch (error) {
  readinessFailure = error
} finally {
  clearTimeout(readyTimer)
  watcher.close()
}
activeVerifier.kill('SIGTERM')
const [code, signal] = await activeVerifierExit
activeVerifier = undefined
activeVerifierExit = undefined
if (readinessFailure) {
  throw new Error('interruption verifier failed before readiness and was joined', {
    cause: readinessFailure,
  })
}
if (code !== 143 || signal !== null) {
  throw new Error(`interrupted verifier exited as code=${code} signal=${signal}`)
}
const interruptionReceipt = JSON.parse(fs.readFileSync(signalReceiptPath))
if (interruptionReceipt.staleSuccess || interruptionReceipt.status !== 'fail') {
  throw new Error('interruption left stale or missing failure receipt')
}
if (interruptionReceipt.failure?.phase !== 'restart') {
  throw new Error('interruption receipt lost active restart phase')
}
if (interruptionReceipt.failure?.terminal !== 'interrupted-process-groups-drained') {
  throw new Error('interruption receipt lost drained process-group terminal')
}
const interruptionLog = fs.readFileSync(interruptionReceipt.failure.logPath)
if (createHash('sha256').update(interruptionLog).digest('hex') !== interruptionReceipt.failure.logSha256) {
  throw new Error('interruption receipt log digest mismatch')
}
console.log('PASS T106 runner interruption receipt and process-group drain')

// Interrupt the actual mutation child after it has materialized the Cargo target.
const mutationDirectory = 'target/production/T106/mutation-interruption-self-test'
fs.mkdirSync(mutationDirectory, {recursive: true})
const mutationReady = `${mutationDirectory}/ready`
fs.rmSync(mutationReady, {force: true})
let mutationWatcher
let mutationTimer
const mutationReadiness = new Promise((resolve, reject) => {
  mutationWatcher = fs.watch(mutationDirectory, () => {
    if (fs.existsSync(mutationReady)) resolve()
  })
  mutationTimer = setTimeout(() => reject(new Error('mutation hold did not become ready')), 10_000)
})
activeVerifier = spawn(process.execPath, ['scripts/verify-t106.mjs'], {
  stdio: 'ignore',
  env: {...process.env, T106_EVIDENCE_DIR: mutationDirectory,
    T106_START_PHASE: 'mutation-controls', T106_SKIP_SELF_TEST: '1',
    T106_MUTATION_HOLD_READY_FILE: mutationReady},
})
activeVerifierExit = once(activeVerifier, 'exit')
let mutationReadinessError
try {
  await mutationReadiness
  if (!fs.existsSync('crates/cordis-core/tests/t106_negative_generated.rs')) {
    throw new Error('mutation hold preceded generated target')
  }
} catch (error) {
  mutationReadinessError = error
} finally {
  clearTimeout(mutationTimer)
  mutationWatcher.close()
  activeVerifier.kill('SIGTERM')
}
const [mutationCode, mutationSignal] = await activeVerifierExit
activeVerifier = undefined
activeVerifierExit = undefined
if (mutationReadinessError) throw mutationReadinessError
if (mutationCode !== 143 || mutationSignal !== null) throw new Error('mutation interruption did not join verifier')
const mutationReceipt = JSON.parse(fs.readFileSync(`${mutationDirectory}/receipt.json`))
if (mutationReceipt.failure?.phase !== 'mutation-controls' ||
    mutationReceipt.failure?.terminal !== 'interrupted-process-groups-drained') {
  throw new Error('mutation interruption lost exact drained terminal')
}
const mutationPid = Number(fs.readFileSync(mutationReady, 'utf8'))
try {
  process.kill(-mutationPid, 0)
  throw new Error('mutation process group survived')
} catch (error) {
  if (error.code !== 'ESRCH') throw error
}
if (fs.existsSync('crates/cordis-core/tests/t106_negative_generated.rs')) {
  throw new Error('mutation interruption stranded generated target')
}
if (fs.existsSync('crates/cordis-core/tests/t106_negative_generated.rs.owner')) {
  throw new Error('mutation interruption stranded target ownership')
}
const discovery = spawnSync('cargo', ['metadata', '--offline', '--no-deps', '--format-version', '1'], {encoding: 'utf8'})
if (discovery.status !== 0) throw new Error(`post-interruption discovery failed: ${discovery.stderr}`)
console.log('PASS T106 mutation interruption generated target removed and discovery succeeds')

// A verifier must never overwrite or remove another run's target.
const occupiedDirectory = 'target/production/T106/occupied-target-self-test'
const occupiedTarget = 'crates/cordis-core/tests/t106_negative_generated.rs'
const occupiedOwner = `${occupiedTarget}.owner`
const occupiedToken = `self-test:${process.pid}:${randomUUID()}`
const occupiedContents = '// foreign target\n'
fs.mkdirSync(occupiedDirectory, {recursive: true})
let occupiedDescriptor
try {
  occupiedDescriptor = fs.openSync(occupiedOwner, 'wx', 0o600)
  fs.writeFileSync(occupiedDescriptor, occupiedToken)
} catch (error) {
  if (occupiedDescriptor !== undefined) fs.closeSync(occupiedDescriptor)
  throw new Error(`occupied-target self-test could not acquire ownership: ${error.message}`)
}
fs.closeSync(occupiedDescriptor)
if (fs.existsSync(occupiedTarget)) {
  fs.rmSync(occupiedOwner)
  throw new Error('occupied-target self-test refused a pre-existing target')
}
try {
  fs.writeFileSync(occupiedTarget, occupiedContents, {flag: 'wx'})
} catch (error) {
  if (fs.readFileSync(occupiedOwner, 'utf8') === occupiedToken) {
    fs.rmSync(occupiedOwner)
  }
  throw error
}
try {
  const occupied = spawnSync(process.execPath, ['scripts/verify-t106.mjs'], {
    encoding: 'utf8',
    env: {...process.env, T106_EVIDENCE_DIR: occupiedDirectory,
      T106_START_PHASE: 'mutation-controls', T106_SKIP_SELF_TEST: '1'},
  })
  if (occupied.status === 0) throw new Error('occupied mutation target unexpectedly passed')
  if (fs.readFileSync(occupiedOwner, 'utf8') !== occupiedToken ||
      fs.readFileSync(occupiedTarget, 'utf8') !== occupiedContents) {
    throw new Error('occupied mutation target was overwritten or deleted')
  }
  const occupiedReceipt = JSON.parse(fs.readFileSync(`${occupiedDirectory}/receipt.json`))
  if (occupiedReceipt.failure?.phase !== 'mutation-controls' ||
      occupiedReceipt.failure?.terminal !== 'runner-error-no-child-process') {
    throw new Error('occupied target refusal lost exact failure evidence')
  }
} finally {
  if (!fs.existsSync(occupiedOwner) ||
      fs.readFileSync(occupiedOwner, 'utf8') !== occupiedToken) {
    throw new Error('occupied-target self-test lost ownership; refusing cleanup')
  }
  if (!fs.existsSync(occupiedTarget) ||
      fs.readFileSync(occupiedTarget, 'utf8') !== occupiedContents) {
    throw new Error('occupied-target self-test target changed; refusing cleanup')
  }
  fs.rmSync(occupiedTarget)
  fs.rmSync(occupiedOwner)
}
console.log('PASS T106 occupied mutation target refused without mutation')

const facts = [...terminalFacts, ...mutationFacts]
validateFacts(facts.join('\n'))
for (const missing of facts) {
  let rejected = false
  try { validateFacts(facts.filter(fact => fact !== missing).join('\n')) } catch { rejected = true }
  if (!rejected) throw new Error(`missing evidence accepted: ${missing}`)
}
console.log('PASS T106 each forced schedule and individual control is required')
