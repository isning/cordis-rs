import fs from 'node:fs'
import {spawn} from 'node:child_process'

const delay = milliseconds => new Promise(resolve => setTimeout(resolve, milliseconds))
const activeRuns = new Set()
let handlersInstalled = false
let shutdownPromise
let shutdownObserver

function terminalError(message, terminal, cause) {
  const error = new Error(message, cause ? {cause} : undefined)
  error.terminal = terminal
  return error
}

function groupExists(pid) {
  if (!pid) return false
  try {
    process.kill(-pid, 0)
    return true
  } catch (error) {
    if (error.code === 'ESRCH') return false
    throw error
  }
}

function signalGroup(pid, signal) {
  if (!pid) return
  try {
    process.kill(-pid, signal)
  } catch (error) {
    if (error.code !== 'ESRCH') throw error
  }
}

async function waitForGroupExit(pid, milliseconds) {
  const deadline = performance.now() + milliseconds
  while (groupExists(pid) && performance.now() < deadline) await delay(10)
  return !groupExists(pid)
}

async function terminateGroup(pid, terminationGraceMs, killWaitMs) {
  if (!groupExists(pid)) return
  signalGroup(pid, 'SIGTERM')
  if (await waitForGroupExit(pid, terminationGraceMs)) return
  signalGroup(pid, 'SIGKILL')
  if (!await waitForGroupExit(pid, killWaitMs)) {
    throw terminalError(
      `process group ${pid} remained live after SIGKILL`,
      'process-group-cleanup-failed',
    )
  }
}

export async function runSupervised(command, args, {
  logFd,
  cwd,
  env,
  timeoutMs,
  terminationGraceMs,
  killWaitMs = terminationGraceMs,
}) {
  const child = spawn(command, args, {
    detached: true,
    cwd,
    env,
    stdio: ['ignore', logFd, logFd],
  })
  child.unref()
  const exitPromise = new Promise((resolve, reject) => {
    child.once('error', reject)
    child.once('exit', (code, signal) => resolve({code, signal}))
  })
  const active = {pid: child.pid, exitPromise, terminationGraceMs, killWaitMs}
  activeRuns.add(active)
  try {
    let timer
    let outcome
    try {
      outcome = await Promise.race([
        exitPromise.then(exit => ({exit})),
        new Promise(resolve => {
          timer = setTimeout(() => resolve({timeout: true}), timeoutMs)
        }),
      ])
    } catch (cause) {
      clearTimeout(timer)
      await terminateGroup(child.pid, terminationGraceMs, killWaitMs)
      throw terminalError(
        `${command} failed before exit: ${cause.message}`,
        child.pid
          ? 'command-monitor-failed-process-group-drained'
          : 'command-start-failed-no-process-group',
        cause,
      )
    }
    clearTimeout(timer)
    if (shutdownPromise) await shutdownPromise
    if (outcome.timeout) {
      await terminateGroup(child.pid, terminationGraceMs, killWaitMs)
      await exitPromise
      throw terminalError(
        `${command} timed out after ${timeoutMs} ms; process group terminated`,
        'timed-out-process-group-terminated',
      )
    }
    await terminateGroup(child.pid, terminationGraceMs, killWaitMs)
    if (outcome.exit.code !== 0) {
      throw terminalError(
        `${command} exited with ${outcome.exit.code ?? outcome.exit.signal}`,
        'command-exited-nonzero-descendants-drained',
      )
    }
  } finally {
    activeRuns.delete(active)
  }
}

async function shutdown(signal) {
  let failed = false
  await Promise.all([...activeRuns].map(async active => {
    try {
      await terminateGroup(active.pid, active.terminationGraceMs, active.killWaitMs)
      await active.exitPromise
    } catch (error) {
      failed = true
      process.stderr.write(`fault supervisor cleanup failed: ${error.message}\n`)
    }
  }))
  const terminal = failed
    ? 'interrupted-process-group-cleanup-failed'
    : 'interrupted-process-groups-drained'
  try {
    await shutdownObserver?.({signal, terminal})
  } catch (error) {
    failed = true
    process.stderr.write(`supervisor shutdown observer failed: ${error.message}\n`)
  }
  process.exit(failed ? 1 : 128 + (signal === 'SIGINT' ? 2 : 15))
}

export function installSupervisorSignalHandlers(observer) {
  if (observer) shutdownObserver = observer
  if (handlersInstalled) return
  handlersInstalled = true
  for (const signal of ['SIGINT', 'SIGTERM']) {
    process.on(signal, () => {
      shutdownPromise ??= shutdown(signal)
    })
  }
}

function pidExists(pid) {
  try {
    process.kill(pid, 0)
    return true
  } catch (error) {
    if (error.code === 'ESRCH') return false
    throw error
  }
}

export async function verifyProcessGroupSupervisor() {
  const directory = fs.mkdtempSync('target/fault-isolation-supervisor-')
  const log = `${directory}/supervisor.log`
  const logFd = fs.openSync(log, 'a')
  const successPid = `${directory}/success-child.pid`
  const timeoutPids = `${directory}/timeout-pids.json`
  try {
    const spawnAndExit = `
      const fs = require('node:fs')
      const {spawn} = require('node:child_process')
      const child = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], {stdio: 'ignore'})
      child.unref()
      fs.writeFileSync(process.argv[1], String(child.pid))
    `
    await runSupervised(process.execPath, ['-e', spawnAndExit, successPid], {
      logFd,
      timeoutMs: 2_000,
      terminationGraceMs: 100,
      killWaitMs: 1_000,
    })
    const orphan = Number(fs.readFileSync(successPid, 'utf8'))
    if (pidExists(orphan)) throw new Error(`successful command left descendant ${orphan} live`)
    fs.writeSync(logFd, 'fault supervisor success-descendants-drained\n')

    const spawnAndHang = `
      const fs = require('node:fs')
      const {spawn} = require('node:child_process')
      process.on('SIGTERM', () => {})
      const child = spawn(process.execPath, ['-e', 'process.on("SIGTERM", () => {}); setInterval(() => {}, 1000)'], {stdio: 'ignore'})
      fs.writeFileSync(process.argv[1], JSON.stringify([process.pid, child.pid]))
      setInterval(() => {}, 1000)
    `
    let timeout
    try {
      await runSupervised(process.execPath, ['-e', spawnAndHang, timeoutPids], {
        logFd,
        timeoutMs: 100,
        terminationGraceMs: 100,
        killWaitMs: 1_000,
      })
    } catch (error) {
      timeout = error
    }
    if (!timeout?.message.includes('timed out')) throw new Error('hung command did not report timeout')
    for (const pid of JSON.parse(fs.readFileSync(timeoutPids, 'utf8'))) {
      if (pidExists(pid)) throw new Error(`timed-out command left process ${pid} live`)
    }
    fs.writeSync(logFd, 'fault supervisor timeout-term-kill-drained\n')

    const interruptPids = `${directory}/interrupt-pids.json`
    const workerLog = `${directory}/interrupt-worker.log`
    const moduleUrl = JSON.stringify(import.meta.url)
    const worker = `
      import fs from 'node:fs'
      import {installSupervisorSignalHandlers, runSupervised} from ${moduleUrl}
      installSupervisorSignalHandlers()
      const logFd = fs.openSync(process.argv[1], 'a')
      const command = \`
        const fs = require('node:fs')
        const {spawn} = require('node:child_process')
        const child = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], {stdio: 'ignore'})
        fs.writeFileSync(process.argv[1], JSON.stringify([process.pid, child.pid]))
        setInterval(() => {}, 1000)
      \`
      const supervised = runSupervised(process.execPath, ['-e', command, process.argv[2]], {
        logFd, timeoutMs: 10_000, terminationGraceMs: 100, killWaitMs: 1_000,
      })
      const deadline = performance.now() + 2_000
      while (!fs.existsSync(process.argv[2]) && performance.now() < deadline) {
        await new Promise(resolve => setTimeout(resolve, 10))
      }
      if (!fs.existsSync(process.argv[2])) throw new Error('supervised command did not publish identities')
      process.kill(process.pid, 'SIGTERM')
      await supervised
    `
    let interrupted
    try {
      await runSupervised(process.execPath, ['--input-type=module', '-e', worker, workerLog, interruptPids], {
        logFd,
        timeoutMs: 5_000,
        terminationGraceMs: 100,
        killWaitMs: 1_000,
      })
    } catch (error) {
      interrupted = error
    }
    if (!interrupted?.message.includes('exited with 143')) {
      throw new Error(`interrupt worker did not exit through its signal handler: ${interrupted?.message}`)
    }
    for (const pid of JSON.parse(fs.readFileSync(interruptPids, 'utf8'))) {
      if (pidExists(pid)) throw new Error(`interrupted runner left process ${pid} live`)
    }
    fs.writeSync(logFd, 'fault supervisor signal-descendants-drained\n')
    return log
  } finally {
    fs.closeSync(logFd)
  }
}
