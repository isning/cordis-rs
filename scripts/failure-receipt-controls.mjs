import fs from 'node:fs'
import {spawn, spawnSync} from 'node:child_process'
import {createHash} from 'node:crypto'
import {once} from 'node:events'

export async function testFailureReceipt(ticket, failurePhase, bypassPhase) {
  const verifier = `scripts/verify-${ticket.toLowerCase()}.mjs`
  const evidenceRoot = `target/production/${ticket}`
  fs.mkdirSync(evidenceRoot, { recursive: true })
  const root = fs.mkdtempSync(`${evidenceRoot}/failure-controls-`)
  const directory = `${root}/failure-self-test`
  fs.mkdirSync(directory, {recursive: true})
  const receiptPath = `${directory}/receipt.json`
  fs.writeFileSync(receiptPath, '{"staleSuccess":true}\n')
  const result = spawnSync(process.execPath, [verifier], {
    encoding: 'utf8',
    env: {
      ...process.env,
      [`${ticket}_EVIDENCE_DIR`]: directory,
      [`${ticket}_INJECT_FAILURE_PHASE`]: failurePhase,
      [`${ticket}_START_PHASE`]: failurePhase,
      [`${ticket}_SKIP_SELF_TEST`]: '1',
    },
  })
  if (result.status === 0) throw new Error(`injected ${ticket} failure unexpectedly passed`)
  const receipt = JSON.parse(fs.readFileSync(receiptPath))
  if (receipt.staleSuccess || receipt.status !== 'fail') throw new Error('stale success receipt survived')
  if (receipt.failure?.phase !== failurePhase) throw new Error('failure receipt lost exact injected phase')
  if (receipt.failure?.terminal !== 'injected-before-command') throw new Error('failure receipt lost exact injected terminal')
  const log = fs.readFileSync(receipt.failure.logPath)
  if (createHash('sha256').update(log).digest('hex') !== receipt.failure.logSha256) {
    throw new Error('failure receipt log digest mismatch')
  }
  console.log(`PASS ${ticket} stale receipt invalidation and exact failure phase/terminal`)

  const startupDirectory = `${root}/startup-failure-self-test`
  const startupReceiptPath = `${startupDirectory}/receipt.json`
  const malformedPlanPath = `${startupDirectory}/malformed-plan.json`
  fs.mkdirSync(startupDirectory, {recursive: true})
  fs.writeFileSync(startupReceiptPath, '{"staleSuccess":true}\n')
  fs.writeFileSync(malformedPlanPath, '{')
  const startupFailure = spawnSync(process.execPath, [verifier], {
    encoding: 'utf8',
    env: {
      ...process.env,
      [`${ticket}_EVIDENCE_DIR`]: startupDirectory,
      [`${ticket}_PLAN_PATH`]: malformedPlanPath,
      [`${ticket}_SKIP_SELF_TEST`]: '1',
    },
  })
  if (startupFailure.status === 0) throw new Error(`malformed ${ticket} plan unexpectedly passed`)
  const startupReceipt = JSON.parse(fs.readFileSync(startupReceiptPath))
  if (startupReceipt.staleSuccess || startupReceipt.status !== 'fail') {
    throw new Error('startup failure preserved stale success evidence')
  }
  if (startupReceipt.failure?.phase !== 'startup') throw new Error('startup failure lost exact phase')
  if (startupReceipt.failure?.terminal !== 'runner-error-no-child-process') {
    throw new Error('startup failure lost exact no-child terminal')
  }
  console.log(`PASS ${ticket} startup failure invalidates stale receipt`)

  const invalidPhaseDirectory = `${root}/invalid-start-phase-self-test`
  const invalidPhaseReceiptPath = `${invalidPhaseDirectory}/receipt.json`
  fs.mkdirSync(invalidPhaseDirectory, {recursive: true})
  fs.writeFileSync(invalidPhaseReceiptPath, '{"staleSuccess":true}\n')
  fs.chmodSync(invalidPhaseReceiptPath, 0o444)
  const invalidPhaseFailure = spawnSync(process.execPath, [verifier], {
    encoding: 'utf8',
    env: {
      ...process.env,
      [`${ticket}_EVIDENCE_DIR`]: invalidPhaseDirectory,
      [`${ticket}_START_PHASE`]: 'not-a-phase',
      [`${ticket}_SKIP_SELF_TEST`]: '1',
    },
  })
  if (invalidPhaseFailure.status === 0) throw new Error(`invalid ${ticket} start phase unexpectedly passed`)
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
  console.log(`PASS ${ticket} invalid start phase invalidates stale receipt`)

  if (bypassPhase) {
    const bypassDirectory = `${root}/self-test-bypass-self-test`
    const bypassReceiptPath = `${bypassDirectory}/receipt.json`
    fs.mkdirSync(bypassDirectory, {recursive: true})
    fs.writeFileSync(bypassReceiptPath, '{"staleSuccess":true}\n')
    const bypassFailure = spawnSync(process.execPath, [verifier], {
      encoding: 'utf8',
      env: {
        ...process.env,
        [`${ticket}_EVIDENCE_DIR`]: bypassDirectory,
        [`${ticket}_START_PHASE`]: bypassPhase,
        [`${ticket}_SKIP_SELF_TEST`]: '1',
      },
    })
    if (bypassFailure.status === 0) throw new Error(`${ticket} self-test bypass unexpectedly published success`)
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
    console.log(`PASS ${ticket} self-test bypass cannot publish passing evidence`)
  }

  const signalDirectory = `${root}/interruption-self-test`
  const signalReceiptPath = `${signalDirectory}/receipt.json`
  const readyPath = `${signalDirectory}/ready`
  fs.mkdirSync(signalDirectory, {recursive: true})
  fs.writeFileSync(signalReceiptPath, '{"staleSuccess":true}\n')
  let readyTimer
  let watcher
  const ready = new Promise((resolve, reject) => {
    watcher = fs.watch(signalDirectory, (_event, filename) => {
      if (filename === 'ready' && fs.existsSync(readyPath)) resolve()
    })
    readyTimer = setTimeout(() => reject(new Error('interruption self-test did not become ready')), 10_000)
  })
  const activeVerifier = spawn(process.execPath, [verifier], {
    stdio: 'ignore',
    env: {
      ...process.env,
      [`${ticket}_EVIDENCE_DIR`]: signalDirectory,
      [`${ticket}_HOLD_PHASE`]: failurePhase,
      [`${ticket}_START_PHASE`]: failurePhase,
      [`${ticket}_SIGNAL_READY_FILE`]: readyPath,
      [`${ticket}_SKIP_SELF_TEST`]: '1',
    },
  })
  const activeVerifierExit = once(activeVerifier, 'exit')
  let shutdown
  const onSignal = signal => {
    shutdown ??= (async () => {
      activeVerifier.kill(signal)
      await activeVerifierExit
      process.exit(128 + (signal === 'SIGINT' ? 2 : 15))
    })()
  }
  process.on('SIGINT', onSignal)
  process.on('SIGTERM', onSignal)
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
  process.off('SIGINT', onSignal)
  process.off('SIGTERM', onSignal)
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
  if (interruptionReceipt.failure?.phase !== failurePhase) {
    throw new Error('interruption receipt lost active injected phase')
  }
  if (interruptionReceipt.failure?.terminal !== 'interrupted-process-groups-drained') {
    throw new Error('interruption receipt lost drained process-group terminal')
  }
  const interruptionLog = fs.readFileSync(interruptionReceipt.failure.logPath)
  if (createHash('sha256').update(interruptionLog).digest('hex') !== interruptionReceipt.failure.logSha256) {
    throw new Error('interruption receipt log digest mismatch')
  }
  console.log(`PASS ${ticket} runner interruption receipt and process-group drain`)
}
