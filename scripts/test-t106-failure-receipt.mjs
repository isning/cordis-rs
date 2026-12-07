import {terminalFacts, mutationFacts, validateFacts} from './t106-evidence.mjs'
import fs from 'node:fs'
import {spawn, spawnSync} from 'node:child_process'
import {randomUUID} from 'node:crypto'
import { testFailureReceipt } from './failure-receipt-controls.mjs'
import {once} from 'node:events'

await testFailureReceipt('T106', 'restart', 'era')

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

const evidenceRoot = fs.mkdtempSync('target/production/T106/mutation-controls-')
// Interrupt the actual mutation child after it has materialized the Cargo target.
const mutationDirectory = `${evidenceRoot}/interruption`
fs.mkdirSync(mutationDirectory, {recursive: true})
const mutationReady = `${mutationDirectory}/ready`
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
const occupiedDirectory = `${evidenceRoot}/occupied-target`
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
