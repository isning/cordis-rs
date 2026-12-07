import assert from 'node:assert/strict'
import { mkdtemp, readFile, rename, writeFile } from 'node:fs/promises'
import { spawn } from 'node:child_process'
import { randomUUID } from 'node:crypto'
import { once } from 'node:events'
import { join } from 'node:path'
import { tmpdir } from 'node:os'
import { fixtureMovePath, FixtureRestoreError, restoreFileFixture, startFixtureRestoreWatchdog } from './t078-fixture-restore.mjs'

const root = await mkdtemp(join(tmpdir(), 'cordis-t078-restore-'))
const fixture = async name => {
  const source = join(root, name)
  const token = randomUUID()
  const moved = fixtureMovePath(source, token)
  await writeFile(source, name)
  return { source, moved, token }
}

const mainFirst = await fixture('main-first')
const waiting = await startFixtureRestoreWatchdog(mainFirst.source, mainFirst.moved, mainFirst.token)
await rename(mainFirst.source, mainFirst.moved)
assert.equal((await restoreFileFixture(mainFirst.source, mainFirst.moved, mainFirst.token)).state, 'restored')
await waiting.cancelAndWait()
assert.equal(await readFile(mainFirst.source, 'utf8'), 'main-first')

const watchdogFirst = await fixture('watchdog-first')
const takeover = await startFixtureRestoreWatchdog(watchdogFirst.source, watchdogFirst.moved, watchdogFirst.token)
await rename(watchdogFirst.source, watchdogFirst.moved)
await takeover.disconnectAndWait()
assert.equal((await restoreFileFixture(watchdogFirst.source, watchdogFirst.moved, watchdogFirst.token)).state, 'already-restored')
assert.equal(await readFile(watchdogFirst.source, 'utf8'), 'watchdog-first')

const sourceOnly = await fixture('source-only-parent-crash')
const ownedHost = spawn(process.execPath, ['-e', "process.on('SIGCONT', () => process.stdout.write('continued\\n')); process.stdout.write('ready\\n'); setInterval(() => {}, 1000)"], {
  stdio: ['ignore', 'pipe', 'inherit'],
})
await once(ownedHost.stdout, 'data')
try {
  process.kill(ownedHost.pid, 'SIGSTOP')
  assert.match(await readFile(`/proc/${ownedHost.pid}/status`, 'utf8'), /^State:\s+T/mu)
  const crashedParent = await startFixtureRestoreWatchdog(sourceOnly.source, sourceOnly.moved, sourceOnly.token, ownedHost.pid)
  const continued = once(ownedHost.stdout, 'data')
  await crashedParent.disconnectAndWait()
  assert.equal(String((await continued)[0]).trim(), 'continued')
  assert.doesNotMatch(await readFile(`/proc/${ownedHost.pid}/status`, 'utf8'), /^State:\s+T/mu)
  assert.equal(await readFile(sourceOnly.source, 'utf8'), 'source-only-parent-crash')
} finally {
  if (ownedHost.exitCode === null && ownedHost.signalCode === null) {
    process.kill(ownedHost.pid, 'SIGCONT')
    ownedHost.kill('SIGTERM')
    await once(ownedHost, 'exit')
  }
}

const cancelled = await fixture('cancel-before-move')
const cancelledWatchdog = await startFixtureRestoreWatchdog(cancelled.source, cancelled.moved, cancelled.token)
await cancelledWatchdog.cancelAndWait()
assert.equal(await readFile(cancelled.source, 'utf8'), 'cancel-before-move')

const deadHostFixture = await fixture('dead-host-moved-fixture')
await rename(deadHostFixture.source, deadHostFixture.moved)
const deadHost = spawn(process.execPath, ['-e', ''], { stdio: 'ignore' })
const deadHostPid = deadHost.pid
await once(deadHost, 'exit')
const deadHostWatchdog = await startFixtureRestoreWatchdog(deadHostFixture.source, deadHostFixture.moved, deadHostFixture.token, deadHostPid)
await assert.rejects(deadHostWatchdog.disconnectAndWait(), error => {
  if (!(error instanceof FixtureRestoreError) || error.code !== 'fixture-restore/watchdog-failed') return false
  const diagnostic = JSON.parse(error.details.stderr.trim())
  const receipt = JSON.parse(error.details.stdout.trim())
  return diagnostic.signal?.ok === false
    && diagnostic.signal.error?.code === 'ESRCH'
    && diagnostic.restore?.ok === true
    && receipt.signal?.error?.code === 'ESRCH'
    && receipt.restore?.value?.state === 'restored'
})
assert.equal(await readFile(deadHostFixture.source, 'utf8'), 'dead-host-moved-fixture')

const conflict = await fixture('conflict')
await rename(conflict.source, conflict.moved)
await writeFile(conflict.source, 'competing run')
await assert.rejects(restoreFileFixture(conflict.source, conflict.moved, conflict.token), error =>
  error instanceof FixtureRestoreError && error.code === 'fixture-restore/conflict')

process.stdout.write('T078 fixture restore protocol passed both restore orders, source-only crash resume, dead-Host ESRCH attempt-all cleanup, cancel-before-move, and conflict refusal\n')
