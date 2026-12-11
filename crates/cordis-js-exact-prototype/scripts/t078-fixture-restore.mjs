import { access, rename } from 'node:fs/promises'
import { fork } from 'node:child_process'
import { fileURLToPath } from 'node:url'

export class FixtureRestoreError extends Error {
  constructor(code, message, details, options) {
    super(message, options)
    this.name = 'FixtureRestoreError'
    this.code = code
    this.details = details
  }
}

const exists = async path => access(path).then(() => true, error => {
  if (error?.code === 'ENOENT') return false
  throw error
})

const errorRecord = error => ({
  name: error?.name ?? 'Error',
  code: error?.code,
  message: error?.message ?? String(error),
  ...error?.details === undefined ? {} : { details: error.details },
})

export function fixtureMovePath(source, token) {
  if (!/^[0-9a-f-]{36}$/u.test(token)) throw new FixtureRestoreError('fixture-restore/invalid-token', 'invalid restore token', { token })
  return `${source}.t078-unavailable-${token}`
}

export async function restoreFileFixture(source, moved, token) {
  const expected = fixtureMovePath(source, token)
  if (moved !== expected) throw new FixtureRestoreError('fixture-restore/path-mismatch', 'restore path does not belong to this run', { source, moved, expected, token })
  for (let attempt = 0; attempt < 3; attempt += 1) {
    const [sourceExists, movedExists] = await Promise.all([exists(source), exists(moved)])
    if (sourceExists && !movedExists) return { state: attempt === 0 ? 'already-restored' : 'restored-by-peer', source, moved, token }
    if (!sourceExists && movedExists) {
      try {
        await rename(moved, source)
        return { state: 'restored', source, moved, token }
      } catch (error) {
        if (error?.code === 'ENOENT') continue
        throw new FixtureRestoreError('fixture-restore/rename-failed', 'fixture rename-back failed', { source, moved, token }, { cause: error })
      }
    }
    throw new FixtureRestoreError(sourceExists ? 'fixture-restore/conflict' : 'fixture-restore/missing',
      sourceExists ? 'source and moved fixture both exist' : 'source and moved fixture are both missing',
      { source, moved, token, sourceExists, movedExists })
  }
  throw new FixtureRestoreError('fixture-restore/race-unresolved', 'fixture restoration race did not converge', { source, moved, token })
}

export async function startFixtureRestoreWatchdog(source, moved, token, hostPid) {
  const child = fork(fileURLToPath(import.meta.url), ['watch', token, source, moved, hostPid === undefined ? '' : String(hostPid)], {
    stdio: ['ignore', 'pipe', 'pipe', 'ipc'],
  })
  let stdout = ''
  let stderr = ''
  child.stdout.on('data', chunk => { stdout += chunk })
  child.stderr.on('data', chunk => { stderr += chunk })
  const pipeClosed = pipe => new Promise(resolve => pipe.once('close', resolve))
  const exited = new Promise(resolve => {
    child.once('error', error => resolve({ code: null, signal: null, childError: errorRecord(error) }))
    child.once('exit', (code, signal) => resolve({ code, signal }))
  })
  const completion = Promise.all([exited, pipeClosed(child.stdout), pipeClosed(child.stderr)])
    .then(([result]) => ({ ...result, stdout, stderr }))
  await new Promise((resolve, reject) => {
    const failed = error => {
      child.off('message', ready)
      child.off('exit', exited)
      reject(error)
    }
    const exited = (code, signal) => failed(new FixtureRestoreError('fixture-restore/watchdog-arm-failed',
      'fixture restore watchdog exited before ready', { code, signal, stdout, stderr }))
    const ready = message => {
      if (message?.type !== 'ready') return
      child.off('message', ready)
      child.off('error', failed)
      child.off('exit', exited)
      resolve()
    }
    child.once('error', failed)
    child.once('exit', exited)
    child.on('message', ready)
  })
  return {
    async wait() {
      const result = await completion
      if (result.code !== 0 || result.childError) throw new FixtureRestoreError('fixture-restore/watchdog-failed', 'fixture restore watchdog failed', result)
      return result
    },
    async cancelAndWait() {
      if (child.exitCode === null && child.signalCode === null) child.send({ type: 'cancel' })
      const result = await completion
      if (result.code !== 0 || result.childError) {
        throw new FixtureRestoreError('fixture-restore/watchdog-failed', 'fixture restore watchdog failed', result)
      }
      return result
    },
    async abandonAndWait() {
      if (child.exitCode === null && child.signalCode === null) child.send({ type: 'abandon' })
      return this.wait()
    },
    async disconnectAndWait() {
      if (child.exitCode === null && child.signalCode === null && child.connected) child.disconnect()
      return this.wait()
    },
  }
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const [mode, token, source, moved, hostPidText] = process.argv.slice(2)
  if (mode !== 'watch' || !token || !source || !moved || typeof process.send !== 'function') {
    throw new FixtureRestoreError('fixture-restore/usage', 'watchdog requires IPC plus token, source, and moved path', {})
  }
  const expected = fixtureMovePath(source, token)
  if (moved !== expected) throw new FixtureRestoreError('fixture-restore/path-mismatch', 'watchdog path does not belong to this run', { source, moved, expected, token })
  let cancelled = false
  let settling = false
  const closeIpc = () => { if (process.connected) process.disconnect() }
  const takeOver = async () => {
    if (settling) return
    settling = true
    let signalError
    let restoreError
    let signalResult = { ok: true, skipped: hostPidText === '' }
    let restoreResult
    try {
      if (hostPidText !== '') {
        const hostPid = Number(hostPidText)
        if (!Number.isSafeInteger(hostPid) || hostPid <= 1) throw new FixtureRestoreError('fixture-restore/invalid-host', 'invalid Host pid', { hostPidText })
        process.kill(hostPid, 'SIGCONT')
        signalResult = { ok: true, signal: 'SIGCONT', hostPid }
      }
    } catch (error) {
      signalError = error
      signalResult = { ok: false, signal: 'SIGCONT', error: errorRecord(error) }
    }
    try {
      restoreResult = { ok: true, value: await restoreFileFixture(source, moved, token) }
    } catch (error) {
      restoreError = error
      restoreResult = { ok: false, error: errorRecord(error) }
    }
    const diagnostic = { type: 'fixture-restore/watchdog-result', token, signal: signalResult, restore: restoreResult }
    process.stdout.write(`${JSON.stringify(diagnostic)}\n`)
    if (signalError !== undefined || restoreError !== undefined) {
      const failure = signalError !== undefined && restoreError !== undefined
        ? new AggregateError([signalError, restoreError], 'watchdog signal and fixture restore both failed', { cause: signalError })
        : signalError ?? restoreError
      process.stderr.write(`${JSON.stringify({ ...diagnostic, failure: errorRecord(failure) })}\n`)
      process.exitCode = 1
    }
    closeIpc()
  }
  process.on('message', message => {
    if (message?.type === 'cancel') {
      cancelled = true
      closeIpc()
    } else if (message?.type === 'abandon') {
      void takeOver()
    }
  })
  process.on('disconnect', () => {
    if (cancelled) return
    void takeOver()
  })
  process.send({ type: 'ready' })
}
