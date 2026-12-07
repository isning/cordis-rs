import fs from 'node:fs'
import {spawn, spawnSync} from 'node:child_process'
import {createHash} from 'node:crypto'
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

const directory = 'target/production/T104/failure-self-test'
fs.mkdirSync(directory, {recursive: true})
const receiptPath = `${directory}/receipt.json`
fs.writeFileSync(receiptPath, '{"staleSuccess":true}\n')
const result = spawnSync(process.execPath, ['scripts/verify-t104.mjs'], {
  encoding: 'utf8',
  env: {
    ...process.env,
    T104_EVIDENCE_DIR: directory,
    T104_INJECT_FAILURE_PHASE: 'restart',
    T104_START_PHASE: 'restart',
    T104_SKIP_SELF_TEST: '1',
  },
})
if (result.status === 0) throw new Error('injected T104 failure unexpectedly passed')
const receipt = JSON.parse(fs.readFileSync(receiptPath))
if (receipt.staleSuccess || receipt.status !== 'fail') throw new Error('stale success receipt survived')
if (receipt.failure?.phase !== 'restart') throw new Error('failure receipt lost exact restart phase')
if (receipt.failure?.terminal !== 'injected-before-command') throw new Error('failure receipt lost exact injected terminal')
const log = fs.readFileSync(receipt.failure.logPath)
if (createHash('sha256').update(log).digest('hex') !== receipt.failure.logSha256) {
  throw new Error('failure receipt log digest mismatch')
}
console.log('PASS T104 stale receipt invalidation and exact failure phase/terminal')

const startupDirectory = 'target/production/T104/startup-failure-self-test'
const startupReceiptPath = `${startupDirectory}/receipt.json`
const malformedPlanPath = `${startupDirectory}/malformed-plan.json`
fs.mkdirSync(startupDirectory, {recursive: true})
fs.writeFileSync(startupReceiptPath, '{"staleSuccess":true}\n')
fs.writeFileSync(malformedPlanPath, '{')
const startupFailure = spawnSync(process.execPath, ['scripts/verify-t104.mjs'], {
  encoding: 'utf8',
  env: {
    ...process.env,
    T104_EVIDENCE_DIR: startupDirectory,
    T104_PLAN_PATH: malformedPlanPath,
    T104_SKIP_SELF_TEST: '1',
  },
})
if (startupFailure.status === 0) throw new Error('malformed T104 plan unexpectedly passed')
const startupReceipt = JSON.parse(fs.readFileSync(startupReceiptPath))
if (startupReceipt.staleSuccess || startupReceipt.status !== 'fail') {
  throw new Error('startup failure preserved stale success evidence')
}
if (startupReceipt.failure?.phase !== 'startup') throw new Error('startup failure lost exact phase')
if (startupReceipt.failure?.terminal !== 'runner-error-no-child-process') {
  throw new Error('startup failure lost exact no-child terminal')
}
console.log('PASS T104 startup failure invalidates stale receipt')

const invalidPhaseDirectory = 'target/production/T104/invalid-start-phase-self-test'
const invalidPhaseReceiptPath = `${invalidPhaseDirectory}/receipt.json`
fs.mkdirSync(invalidPhaseDirectory, {recursive: true})
fs.writeFileSync(invalidPhaseReceiptPath, '{"staleSuccess":true}\n')
fs.chmodSync(invalidPhaseReceiptPath, 0o444)
const invalidPhaseFailure = spawnSync(process.execPath, ['scripts/verify-t104.mjs'], {
  encoding: 'utf8',
  env: {
    ...process.env,
    T104_EVIDENCE_DIR: invalidPhaseDirectory,
    T104_START_PHASE: 'not-a-phase',
    T104_SKIP_SELF_TEST: '1',
  },
})
if (invalidPhaseFailure.status === 0) throw new Error('invalid T104 start phase unexpectedly passed')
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
console.log('PASS T104 invalid start phase invalidates stale receipt')

const bypassDirectory = 'target/production/T104/self-test-bypass-self-test'
const bypassReceiptPath = `${bypassDirectory}/receipt.json`
fs.mkdirSync(bypassDirectory, {recursive: true})
fs.writeFileSync(bypassReceiptPath, '{"staleSuccess":true}\n')
const bypassFailure = spawnSync(process.execPath, ['scripts/verify-t104.mjs'], {
  encoding: 'utf8',
  env: {
    ...process.env,
    T104_EVIDENCE_DIR: bypassDirectory,
    T104_START_PHASE: 'era',
    T104_SKIP_SELF_TEST: '1',
  },
})
if (bypassFailure.status === 0) throw new Error('T104 self-test bypass unexpectedly published success')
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
console.log('PASS T104 self-test bypass cannot publish passing evidence')

const signalDirectory = 'target/production/T104/interruption-self-test'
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
activeVerifier = spawn(process.execPath, ['scripts/verify-t104.mjs'], {
  stdio: 'ignore',
  env: {
    ...process.env,
    T104_EVIDENCE_DIR: signalDirectory,
    T104_HOLD_PHASE: 'restart',
    T104_START_PHASE: 'restart',
    T104_SIGNAL_READY_FILE: readyPath,
    T104_SKIP_SELF_TEST: '1',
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
console.log('PASS T104 runner interruption receipt and process-group drain')
