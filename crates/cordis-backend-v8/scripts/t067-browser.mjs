import { readFile } from 'node:fs/promises'
import { spawn } from 'node:child_process'

const [chromium, url, profile, netlog] = process.argv.slice(2)
if (!chromium || !url || !profile || !netlog) throw new Error('usage: t067-browser.mjs <chromium> <url> <profile> <netlog>')

const browser = spawn(chromium, [
  '--headless=new',
  '--no-sandbox',
  '--disable-gpu',
  '--hide-scrollbars',
  '--remote-debugging-port=0',
  `--user-data-dir=${profile}`,
  `--log-net-log=${netlog}`,
  'about:blank',
], { stdio: ['ignore', 'ignore', 'ignore'] })

let launchError
browser.on('error', error => { launchError = error })

const delay = ms => new Promise(resolve => setTimeout(resolve, ms))
async function devtoolsAddress() {
  const file = `${profile}/DevToolsActivePort`
  for (let attempt = 0; attempt < 200; attempt += 1) {
    try {
      const [port, path] = (await readFile(file, 'utf8')).trim().split('\n')
      if (port && path) return `ws://127.0.0.1:${port}${path}`
    } catch {}
    if (launchError) throw launchError
    if (browser.exitCode !== null || browser.signalCode !== null) {
      throw new Error(`Chromium exited before DevTools became ready: ${browser.exitCode ?? browser.signalCode}`)
    }
    await delay(25)
  }
  throw new Error('Chromium DevTools startup timed out')
}

try {
  const socket = new WebSocket(await devtoolsAddress())
  await new Promise((resolve, reject) => {
    socket.addEventListener('open', resolve, { once: true })
    socket.addEventListener('error', reject, { once: true })
  })
  let nextId = 0
  const pending = new Map()
  socket.addEventListener('message', event => {
    const message = JSON.parse(event.data)
    if (message.id === undefined) return
    const completion = pending.get(message.id)
    if (!completion) return
    pending.delete(message.id)
    message.error ? completion.reject(new Error(message.error.message)) : completion.resolve(message.result)
  })
  const send = (method, params = {}, sessionId) => new Promise((resolve, reject) => {
    const id = ++nextId
    pending.set(id, { resolve, reject })
    socket.send(JSON.stringify({ id, method, params, ...(sessionId ? { sessionId } : {}) }))
  })
  const { targetId } = await send('Target.createTarget', { url: 'about:blank' })
  const { sessionId } = await send('Target.attachToTarget', { targetId, flatten: true })
  await send('Page.enable', {}, sessionId)
  await send('Page.navigate', { url }, sessionId)
  let value
  for (let attempt = 0; attempt < 400; attempt += 1) {
    const result = await send('Runtime.evaluate', {
      expression: `(() => ({
        bootRev: globalThis.__DSH_BOOT__?.rev,
        entryCount: globalThis.__DSH_BOOT__?.entries?.length,
        batchCount: globalThis.__DSH_BOOT__?.batches?.length,
        loaderMode: globalThis.__ModuleLoader__?.mode,
        bootSurface: document.querySelector('[data-dsh-boot]') !== null,
        rootText: document.querySelector('#root')?.textContent ?? '',
        resources: performance.getEntriesByType('resource').map(entry => entry.name),
      }))()`,
      returnByValue: true,
    }, sessionId)
    value = result.result.value
    if (value?.bootSurface && value?.loaderMode === 'live') break
    await delay(25)
  }
  socket.close()
  process.stdout.write(`${JSON.stringify(value)}\n`)
} finally {
  if (!launchError && browser.exitCode === null && browser.signalCode === null) {
    const exited = new Promise(resolve => browser.once('exit', resolve))
    browser.kill('SIGTERM')
    const timer = setTimeout(() => {
      if (browser.exitCode === null && browser.signalCode === null) {
        try { browser.kill('SIGKILL') } catch {}
      }
    }, 5000)
    timer.unref()
    try {
      await exited
    } finally {
      clearTimeout(timer)
    }
  }
}
