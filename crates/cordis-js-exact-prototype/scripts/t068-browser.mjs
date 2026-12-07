import { readFile, readdir, rename, stat, writeFile } from 'node:fs/promises'
import { spawn } from 'node:child_process'
import { createHash, randomUUID } from 'node:crypto'
import { join } from 'node:path'
import { SESSION_STREAM_SELECTOR_ID, selectSessionStreamFrames } from './t076-stream-selector.mjs'
import { fixtureMovePath, restoreFileFixture, startFixtureRestoreWatchdog } from './t078-fixture-restore.mjs'

const [chromium, launchUrlFile, profile, netlog, mode] = process.argv.slice(2)
if (!chromium || !launchUrlFile || !profile || !netlog) {
  throw new Error('usage: t068-browser.mjs <chromium> <launch-url-file> <profile> <netlog> [--event-reconnect|--settings-read|--settings-mutate|--sessions|--prompt-receipt|--workspace-files|--file-transfer|--terminal-shell|--plugin-lazy|--interaction]')
}
const verifyEventReconnect = mode === '--event-reconnect'
const verifySettingsRead = mode === '--settings-read'
const verifySettingsMutate = mode === '--settings-mutate'
const verifySettings = verifySettingsRead || verifySettingsMutate
const verifySessionReply = mode === '--sessions'
const verifyPromptReceipt = mode === '--prompt-receipt'
const verifyFileTransfer = mode === '--file-transfer'
const verifyWorkspaceFiles = mode === '--workspace-files' || verifyFileTransfer
const verifyPluginLazy = mode === '--plugin-lazy'
const verifyInteraction = mode === '--interaction'
const verifyTerminalShell = mode === '--terminal-shell' || verifyPluginLazy
const verifyManaged = process.env.CORDIS_T068_MANAGED === '1'
const verifySessions = verifySessionReply || verifyPromptReceipt || verifyWorkspaceFiles || verifyTerminalShell || verifyInteraction
if (mode !== undefined && ![
  verifyEventReconnect, verifySettings, verifySessions, verifyPluginLazy,
].some(Boolean)) {
  throw new Error(`unknown browser verification mode: ${mode}`)
}
const launchUrl = (await readFile(launchUrlFile, 'utf8')).trim()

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

const delay = ms => new Promise(resolve => setTimeout(resolve, ms))
const hasId = id => typeof id === 'string' && id.length > 0
const OPERATION_TIMEOUT_MS = 5000
function bounded(promise, label, timeoutMs = OPERATION_TIMEOUT_MS) {
  let timeout
  return Promise.race([
    promise,
    new Promise((_, reject) => {
      timeout = setTimeout(() => reject(new Error(`${label} timed out after ${timeoutMs}ms`)), timeoutMs)
    }),
  ]).finally(() => clearTimeout(timeout))
}
const exited = () => browser.exitCode !== null || browser.signalCode !== null
async function waitForBrowserExit(timeoutMs) {
  if (exited()) return true
  return new Promise(resolve => {
    const onExit = () => {
      clearTimeout(timeout)
      resolve(true)
    }
    const timeout = setTimeout(() => {
      browser.off('exit', onExit)
      resolve(false)
    }, timeoutMs)
    browser.once('exit', onExit)
  })
}

async function terminateOwnedBrowser() {
  if (exited()) return
  if (!browser.kill('SIGTERM')) throw new Error('failed to signal owned Chromium with SIGTERM')
  if (await waitForBrowserExit(5000)) return
  if (!browser.kill('SIGKILL')) throw new Error('failed to signal owned Chromium with SIGKILL')
  if (!await waitForBrowserExit(5000)) throw new Error('owned Chromium did not exit after SIGKILL')
}

async function devtoolsAddress() {
  const file = `${profile}/DevToolsActivePort`
  for (let attempt = 0; attempt < 200; attempt += 1) {
    try {
      const [port, path] = (await readFile(file, 'utf8')).trim().split('\n')
      if (port && path) return `ws://127.0.0.1:${port}${path}`
    } catch {}
    if (browser.exitCode !== null) throw new Error(`Chromium exited before DevTools became ready: ${browser.exitCode}`)
    await delay(25)
  }
  throw new Error('Chromium DevTools startup timed out')
}

try {
  const socket = new WebSocket(await devtoolsAddress())
  await bounded(new Promise((resolve, reject) => {
    socket.addEventListener('open', resolve, { once: true })
    socket.addEventListener('error', reject, { once: true })
  }), 'DevTools WebSocket open')
  let nextId = 0
  let protocolSequence = 0
  const pending = new Map()
  const sessions = new Map()
  let primaryRecord
  const closedSockets = new Set()
  const downloadEvents = []
  socket.addEventListener('message', event => {
    const messageSequence = ++protocolSequence
    const message = JSON.parse(event.data)
    if (message.id !== undefined) {
      const completion = pending.get(message.id)
      if (!completion) return
      pending.delete(message.id)
      clearTimeout(completion.timeout)
      message.error ? completion.reject(new Error(message.error.message)) : completion.resolve(message.result, messageSequence)
      return
    }
    if (message.method === 'Network.webSocketClosed') {
      closedSockets.add(message.params.requestId)
      for (const candidate of sessions.values()) {
        const current = candidate.sockets.get(message.params.requestId)
        if (current) current.closed = true
      }
    }
    if (message.method === 'Target.attachedToTarget' && verifyFileTransfer && primaryRecord) {
      sessions.set(message.params.sessionId, primaryRecord)
      void send('Network.enable', {}, message.params.sessionId)
      return
    }
    if (message.method === 'Browser.downloadWillBegin' || message.method === 'Browser.downloadProgress') {
      downloadEvents.push({ method: message.method, ...message.params })
      return
    }
    const record = sessions.get(message.sessionId)
    if (!record) return
    if (message.method === 'Network.webSocketFrameReceived' || message.method === 'Network.webSocketFrameSent') {
      const payload = message.params.response?.payloadData
      if (typeof payload === 'string') {
        let value
        try { value = JSON.parse(payload) } catch { value = payload }
        record.frames.push({
          protocolSequence: messageSequence,
          direction: message.method === 'Network.webSocketFrameSent' ? 'sent' : 'received',
          requestId: message.params.requestId,
          opcode: message.params.response?.opcode,
          value,
        })
      }
    }
    if (message.method === 'Network.requestWillBeSent' && message.params.request.method === 'POST'
      && new URL(message.params.request.url).pathname.startsWith('/api/')) {
      record.rpc.push({ requestId: message.params.requestId, cdpSessionId: message.sessionId, method: message.params.request.method,
        url: message.params.request.url, postData: message.params.request.postData, status: undefined })
    }
    if (message.method === 'Network.requestWillBeSent') {
      record.requests.push({
        requestId: message.params.requestId,
        method: message.params.request.method,
        url: message.params.request.url,
        pathname: new URL(message.params.request.url).pathname,
        status: undefined,
      })
    }
    if (message.method === 'Network.requestWillBeSent' && message.params.redirectResponse) {
      const response = message.params.redirectResponse
      record.documents.push({ url: response.url, status: response.status })
    } else if (message.method === 'Network.responseReceived') {
      const response = message.params.response
      if (message.params.type === 'Document') record.documents.push({ url: response.url, status: response.status })
      const request = record.requests.findLast(entry => entry.requestId === message.params.requestId)
      if (request !== undefined) {
        request.status = response.status
        request.mimeType = response.mimeType
      }
      const rpc = record.rpc.find(entry => entry.requestId === message.params.requestId)
      if (rpc !== undefined) rpc.status = response.status
    } else if (message.method === 'Network.loadingFinished') {
      const rpc = record.rpc.find(entry => entry.requestId === message.params.requestId)
      if (rpc !== undefined) {
        void send('Network.getResponseBody', { requestId: rpc.requestId }, rpc.cdpSessionId)
          .then(body => { rpc.responseBody = body.body })
          .catch(error => { rpc.responseBodyError = String(error) })
      }
    } else if (message.method === 'Network.webSocketCreated') {
      record.sockets.set(message.params.requestId, { requestId: message.params.requestId, url: message.params.url, handshakeStatus: undefined, closed: false })
    } else if (message.method === 'Network.webSocketHandshakeResponseReceived') {
      const current = record.sockets.get(message.params.requestId)
      if (current) current.handshakeStatus = message.params.response.status
    } else if (message.method === 'Network.webSocketClosed') {
      const current = record.sockets.get(message.params.requestId)
      if (current) current.closed = true
    }
  })
  const sendCommand = (method, params, sessionId, tracked) => new Promise((resolve, reject) => {
    const id = ++nextId
    const timeout = setTimeout(() => {
      if (!pending.delete(id)) return
      reject(new Error(`CDP ${method} timed out after ${OPERATION_TIMEOUT_MS}ms`))
    }, OPERATION_TIMEOUT_MS)
    const dispatchSequence = ++protocolSequence
    pending.set(id, {
      resolve: (result, acknowledgementSequence) => resolve(tracked
        ? { result, dispatchSequence, acknowledgementSequence }
        : result),
      reject,
      timeout,
    })
    socket.send(JSON.stringify({ id, method, params, ...(sessionId ? { sessionId } : {}) }))
  })
  const send = (method, params = {}, sessionId) => sendCommand(method, params, sessionId, false)
  const sendTracked = (method, params = {}, sessionId) => sendCommand(method, params, sessionId, true)
  if (verifyFileTransfer) {
    await send('Target.setAutoAttach', { autoAttach: true, waitForDebuggerOnStart: false, flatten: true })
    await send('Browser.setDownloadBehavior', {
      behavior: 'allow', downloadPath: process.env.CORDIS_T078_DOWNLOAD_DIR, eventsEnabled: true,
    })
  }
  socket.addEventListener('close', () => {
    for (const [id, completion] of pending) {
      pending.delete(id)
      clearTimeout(completion.timeout)
      completion.reject(new Error('DevTools WebSocket closed with a CDP request pending'))
    }
  }, { once: true })

  const cleanUrl = new URL(launchUrl)
  cleanUrl.search = ''
  cleanUrl.hash = ''

  const { browserContextId: anonymousContext } = await send('Target.createBrowserContext')
  const { targetId: anonymousTarget } = await send('Target.createTarget', {
    url: 'about:blank',
    browserContextId: anonymousContext,
  })
  const { sessionId: anonymousSession } = await send('Target.attachToTarget', { targetId: anonymousTarget, flatten: true })
  sessions.set(anonymousSession, { documents: [], sockets: new Map(), rpc: [], frames: [], requests: [] })
  await send('Network.enable', {}, anonymousSession)
  await send('Page.enable', {}, anonymousSession)
  await send('Page.navigate', { url: cleanUrl.href }, anonymousSession)
  for (let attempt = 0; attempt < 200 && sessions.get(anonymousSession).documents.length === 0; attempt += 1) await delay(10)
  const anonymousStatus = sessions.get(anonymousSession).documents.at(-1)?.status
  const anonymousRpcProbe = await send('Runtime.evaluate', {
    expression: `(async () => {
      const response = await fetch(${JSON.stringify(new URL('api/pluginInventory/list', cleanUrl).href)}, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({
          type: 'client-request',
          rpcId: crypto.randomUUID(),
          method: 'pluginInventory/list',
          payload: { args: {} },
        }),
      })
      return { status: response.status, body: await response.text() }
    })()`,
    awaitPromise: true,
    returnByValue: true,
  }, anonymousSession)
  if (anonymousRpcProbe.exceptionDetails !== undefined) {
    throw new Error(anonymousRpcProbe.exceptionDetails.exception?.description ?? anonymousRpcProbe.exceptionDetails.text)
  }
  const anonymousRpc = anonymousRpcProbe.result.value
  await send('Target.disposeBrowserContext', { browserContextId: anonymousContext })

  const { targetId } = await send('Target.createTarget', { url: 'about:blank' })
  const { sessionId } = await send('Target.attachToTarget', { targetId, flatten: true })
  if (verifyFileTransfer) {
    await send('Target.setAutoAttach', { autoAttach: true, waitForDebuggerOnStart: false, flatten: true }, sessionId)
  }
  const record = { documents: [], sockets: new Map(), rpc: [], frames: [], requests: [] }
  primaryRecord = record
  sessions.set(sessionId, record)
  await send('Network.enable', {}, sessionId)
  await send('Page.enable', {}, sessionId)
  if (verifyFileTransfer) {
    await send('Page.addScriptToEvaluateOnNewDocument', { source: `(() => {
      const NativeWorker = globalThis.Worker
      if (typeof NativeWorker !== 'function') return
      globalThis.__T078_UPLOAD_WORKER_MESSAGES__ = []
      globalThis.Worker = new Proxy(NativeWorker, {
        construct(Target, args, NewTarget) {
          const worker = Reflect.construct(Target, args, NewTarget)
          worker.addEventListener('message', event => {
            const value = event.data
            if (value?.kind !== 'complete') return
            globalThis.__T078_UPLOAD_WORKER_MESSAGES__.push(JSON.parse(JSON.stringify(value)))
          })
          return worker
        },
      })
    })()` }, sessionId)
  }
  await send('Page.navigate', { url: launchUrl }, sessionId)
  let value
  let ready = false
  for (let attempt = 0; attempt < 600; attempt += 1) {
    const result = await send('Runtime.evaluate', {
      expression: `(() => ({
        bootRev: globalThis.__DSH_BOOT__?.rev,
        entryCount: globalThis.__DSH_BOOT__?.entries?.length,
        batchCount: globalThis.__DSH_BOOT__?.batches?.length,
        loaderMode: globalThis.__ModuleLoader__?.mode,
        bootSurface: document.querySelector('[data-dsh-boot]') !== null,
        rootText: document.querySelector('#root')?.textContent ?? '',
        cleanLocation: location.href,
        resources: performance.getEntriesByType('resource').map(entry => entry.name),
      }))()`,
      returnByValue: true,
    }, sessionId)
    value = result.result.value
    const connected = [...record.sockets.values()].some(entry => entry.url.endsWith('/api/remote.mux') && entry.handshakeStatus === 101)
    const rendered = value?.bootSurface === !verifyManaged && value?.rootText.length > 0
    if (rendered && value.loaderMode === 'live' && connected
      && !value?.rootText.includes('Failed to load plugins')) {
      ready = true
      break
    }
    await delay(25)
  }
  if (!ready) throw new Error('authenticated browser did not reach live boot and mux readiness')
  const remoteProbe = await send('Runtime.evaluate', {
    expression: `(async () => {
      const call = async (method, args, timeout = 5000) => {
        const rpcId = crypto.randomUUID()
        const response = await fetch('api/' + method, {
          method: 'POST',
          signal: AbortSignal.timeout(timeout),
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ type: 'client-request', rpcId, method, payload: { args } }),
        })
        const text = await response.text()
        let body
        try { body = JSON.parse(text) } catch { body = text }
        return { status: response.status, body }
      }
      if (${JSON.stringify(verifySettings)}) {
        let settingsRead
        let lastError
        const deadline = Date.now() + 4000
        while (Date.now() < deadline) {
          try {
            settingsRead = await call('settings/describe', {}, 750)
            lastError = undefined
          } catch (error) {
            lastError = String(error)
          }
          const namespaces = settingsRead?.body?.result?.value?.namespaces
          if (Array.isArray(namespaces) && namespaces.some(namespace => namespace.ns === 'ui-theme')) break
          await new Promise(resolve => setTimeout(resolve, 25))
        }
        return {
          rootText: document.querySelector('#root')?.textContent ?? '',
          settingsRead: settingsRead ?? { status: 0, body: { readinessError: lastError } },
        }
      }
      return {
        rootText: document.querySelector('#root')?.textContent ?? '',
        inventory: await call('pluginInventory/list', {}),
        invalidArguments: await call('pluginInventory/list', { unexpected: true }),
        missingMethod: await call('pluginInventory/missing', {}),
      }
    })()`,
    awaitPromise: true,
    returnByValue: true,
  }, sessionId)
  if (remoteProbe.exceptionDetails !== undefined) {
    throw new Error(remoteProbe.exceptionDetails.exception?.description ?? remoteProbe.exceptionDetails.text)
  }
  const remote = remoteProbe.result.value
  let sessionUi
  let workspaceUi
  let terminalUi
  let pluginUi
  let interactionUi
  if (verifySessions) {
    let noticeClicked = false
    for (let attempt = 0; attempt < 200; attempt += 1) {
      const notice = await send('Runtime.evaluate', {
        expression: `(() => {
          const button = [...document.querySelectorAll('button')]
            .find(candidate => /^(continue|继续)$/i.test(candidate.textContent?.trim() ?? ''))
          button?.click()
          return { clicked: button !== undefined, inert: document.querySelector('#root')?.inert === true }
        })()`, returnByValue: true,
      }, sessionId)
      noticeClicked ||= notice.result.value?.clicked === true
      if (noticeClicked && !notice.result.value?.inert) break
      await delay(25)
    }
    const noticeState = await send('Runtime.evaluate', {
      expression: `({ inert: document.querySelector('#root')?.inert === true,
        text: document.querySelector('[role="dialog"][aria-label="Preview Notice"]')?.textContent })`,
      returnByValue: true,
    }, sessionId)
    if (noticeState.result.value?.inert) {
      const rpc = record.rpc.filter(entry => new URL(entry.url).pathname.includes('settings')).slice(-5)
      const bodies = []
      for (const entry of rpc) {
        let body
        try { body = (await send('Network.getResponseBody', { requestId: entry.requestId }, sessionId)).body } catch (error) { body = String(error) }
        bodies.push({ ...entry, body })
      }
      throw new Error(`T074 stage preview-notice: ${JSON.stringify({ notice: noticeState.result.value, rpc: bodies })}`)
    }
    let createdRequest
    let directCreatedBody
    if (verifyWorkspaceFiles || verifyTerminalShell) {
      const workspaceRoot = process.env.CORDIS_T077_WORKSPACE_ROOT
      if (!workspaceRoot) throw new Error('T077 workspace root is missing')
      const direct = await send('Runtime.evaluate', {
        expression: `(async () => {
          const invoke = async (method, args) => {
            const rpcId = crypto.randomUUID()
            const response = await fetch('api/' + method, {
              method: 'POST', headers: { 'content-type': 'application/json' },
              body: JSON.stringify({ type: 'client-request', rpcId, method, payload: { args } }),
            })
            return { rpcId, status: response.status, body: await response.json() }
          }
          const workspace = await invoke('workspace/create', { request: { path: ${JSON.stringify(workspaceRoot)} } })
          return { workspace }
        })()`, awaitPromise: true, returnByValue: true,
      }, sessionId)
      if (direct.exceptionDetails !== undefined) throw new Error(direct.exceptionDetails.exception?.description ?? direct.exceptionDetails.text)
      directCreatedBody = direct.result.value
      const workspaceId = directCreatedBody.workspace?.body?.result?.value?.workspace?.workspaceId
      const workspace = directCreatedBody.workspace
      if (!hasId(workspaceId) || workspace.status !== 200 || !hasId(workspace.rpcId)
        || workspace.body?.rpcId !== workspace.rpcId || workspace.body?.result?.ok !== true) {
        throw new Error('T077 stage workspace-create: correlated workspace response is missing')
      }
      await send('Runtime.evaluate', {
        expression: `document.querySelector('[aria-label="Open sidebar"]')?.click()`, returnByValue: true,
      }, sessionId)
      const workspaceSessionStart = record.rpc.length
      let clickedWorkspace = false
      for (let attempt = 0; attempt < 400; attempt += 1) {
        const clicked = await send('Runtime.evaluate', {
          expression: `(() => {
            const row = document.querySelector(${JSON.stringify(`[data-row-key="workspace:${workspaceId}"]`)})
            const button = [...(row?.querySelectorAll('button') ?? [])].find(candidate => /^New session in /i.test(candidate.getAttribute('aria-label') ?? ''))
            button?.click()
            return button !== undefined
          })()`, returnByValue: true,
        }, sessionId)
        clickedWorkspace = clicked.result.value === true
        if (clickedWorkspace) break
        await delay(25)
      }
      if (!clickedWorkspace) throw new Error(`T077 stage workspace-create: official workspace row did not render ${workspaceId}`)
      for (let attempt = 0; attempt < 200; attempt += 1) {
        createdRequest = record.rpc.slice(workspaceSessionStart).find(entry => {
          if (new URL(entry.url).pathname !== '/api/session/create'
            || (entry.responseBody === undefined && entry.responseBodyError === undefined)) return false
          try {
            const request = JSON.parse(entry.postData)
            return request?.type === 'client-request' && request.method === 'session/create'
              && hasId(request.rpcId) && request.payload?.args?.request?.workspaceId === workspaceId
          } catch {
            return false
          }
        })
        if (createdRequest) break
        await delay(25)
      }
      if (!createdRequest) throw new Error('T077 stage workspace-session: exact workspace Session request did not settle')
      const request = JSON.parse(createdRequest.postData)
      const response = JSON.parse(createdRequest.responseBody ?? 'null')
      if (createdRequest.status !== 200 || response?.rpcId !== request.rpcId) {
        throw new Error('T077 stage workspace-session: Session response did not match the request')
      }
    }
    for (let attempt = 0; !createdRequest && attempt < 600; attempt += 1) {
      const clicked = await send('Runtime.evaluate', {
        expression: `(() => {
          const tree = document.querySelector('[role="tree"][aria-label="Sessions"]')
          const target = [...(tree?.querySelectorAll('button') ?? []), ...document.querySelectorAll('button')]
            .find(button => /^New session$/i.test(button.getAttribute('aria-label') ?? ''))
          if (!target) return false
          target.click()
          return true
        })()`,
        returnByValue: true,
      }, sessionId)
      if (clicked.result.value) break
      await delay(25)
    }
    for (let attempt = 0; !createdRequest && attempt < 40; attempt += 1) {
      createdRequest = record.rpc.find(entry => new URL(entry.url).pathname === '/api/session/create'
        && (entry.responseBody !== undefined || entry.responseBodyError !== undefined))
      if (createdRequest) break
      await delay(25)
    }
    if (!createdRequest) {
      await send('Runtime.evaluate', {
        expression: `(() => {
          const target = [...document.querySelectorAll('button')]
            .find(button => /^Choose workspace$/i.test(button.getAttribute('aria-label') ?? ''))
          target?.click()
          return target !== undefined
        })()`,
      }, sessionId)
      for (let attempt = 0; attempt < 200; attempt += 1) {
        const selected = await send('Runtime.evaluate', {
          expression: `(() => {
            const target = document.querySelector('[role="menuitem"]')
            target?.click()
            return target !== null
          })()`,
          returnByValue: true,
        }, sessionId)
        if (selected.result.value) break
        await delay(25)
      }
      for (let attempt = 0; attempt < 600; attempt += 1) {
        createdRequest = record.rpc.find(entry => new URL(entry.url).pathname === '/api/session/create'
          && (entry.responseBody !== undefined || entry.responseBodyError !== undefined))
        if (createdRequest) break
        await delay(25)
      }
    }
    if (!createdRequest) {
      const diagnostic = await send('Runtime.evaluate', {
        expression: `({ text: document.body?.innerText, buttons: [...document.querySelectorAll('button')].map(button => ({ text: button.textContent, aria: button.getAttribute('aria-label'), disabled: button.disabled })) })`,
        returnByValue: true,
      }, sessionId)
      throw new Error(`T074 stage create: official UI did not complete session/create: ${JSON.stringify({ ui: diagnostic.result.value, rpc: record.rpc, frames: record.frames.slice(-12) })}`)
    }
    if (!createdRequest.responseBody) {
      throw new Error(`T074 stage create: empty response: ${JSON.stringify(createdRequest)}`)
    }
    const createdBody = JSON.parse(createdRequest.responseBody)
    if (createdBody?.result?.ok !== true) {
      throw new Error(`T074 stage create: ${JSON.stringify(createdBody)}`)
    }
    const createdSessionId = createdBody.result.value?.sessionId
    if (!hasId(createdSessionId)) {
      throw new Error('T074 stage create: response omitted the session identity')
    }
    if (verifyPluginLazy) {
      const lazyPath = '/plugins/@deepseek-ai/dsh-client-ui-sidebar-terminal/client.terminal.js'
      let panelClicked = false
      for (let attempt = 0; attempt < 200; attempt += 1) {
        const clicked = await send('Runtime.evaluate', {
          expression: `(() => {
            let button = [...document.querySelectorAll('button')].find(candidate => /^Plugins$/i.test(candidate.getAttribute('aria-label') ?? ''))
            if (!button) {
              document.querySelector('nav button[aria-haspopup="menu"]')?.click()
              button = [...document.querySelectorAll('[role="menuitem"], button')].find(candidate => /^Plugins$/i.test(candidate.textContent?.trim() ?? ''))
            }
            button?.click()
            return button !== undefined
          })()`,
          returnByValue: true,
        }, sessionId)
        panelClicked = clicked.result.value === true
        if (panelClicked) break
        await delay(25)
      }
      if (!panelClicked) throw new Error('T080 stage plugin-navigation: official Plugins entry did not render')
      let page
      let initialPage
      let moreClicked = false
      for (let attempt = 0; attempt < 600; attempt += 1) {
        const rendered = await send('Runtime.evaluate', {
          expression: `(() => {
            const panel = document.querySelector('[data-plugin-panel]')
            const cards = [...(panel?.querySelectorAll('[data-plugin-package]') ?? [])]
            const items = [...(panel?.querySelectorAll('[data-plugin-item]') ?? [])]
            return {
              present: panel !== null,
              busy: panel?.getAttribute('aria-busy'),
              title: panel?.querySelector('[data-plugin-header-part="title"]')?.textContent?.trim() ?? '',
              intro: panel?.querySelector('[data-plugin-header-part="intro"]')?.textContent?.trim() ?? '',
              packages: cards.map(card => card.getAttribute('data-plugin-package')),
              items: items.map(card => card.getAttribute('data-plugin-item')),
              text: panel?.textContent ?? '',
              groups: [...(panel?.querySelectorAll('[data-plugin-group]') ?? [])].map(group => group.getAttribute('data-plugin-group')),
            }
          })()`, returnByValue: true,
        }, sessionId)
        page = rendered.result.value
        if (page?.present && page.busy === 'false' && initialPage === undefined) initialPage = page
        if (page?.present && page.busy === 'false' && page.packages.length + page.items.length > 0) break
        if (page?.present && page.busy === 'false' && !moreClicked) {
          const more = await send('Runtime.evaluate', {
            expression: `(() => { const button = document.querySelector('[data-plugin-group="extensions"] button'); button?.click(); return button !== null })()`,
            returnByValue: true,
          }, sessionId)
          moreClicked = more.result.value === true
        }
        await delay(25)
      }
      if (!page?.present || page.busy !== 'false' || page.packages.length + page.items.length === 0) {
        const pluginRpc = []
        for (const entry of record.rpc.filter(candidate => new URL(candidate.url).pathname.startsWith('/api/pluginManager/'))) {
          let response
          try { response = JSON.parse((await send('Network.getResponseBody', { requestId: entry.requestId }, sessionId)).body) } catch {}
          pluginRpc.push({ pathname: new URL(entry.url).pathname, status: entry.status, postData: entry.postData, response })
        }
        throw new Error(`T080 stage plugin-list: official Plugins page did not settle: ${JSON.stringify({ page, pluginRpc })}`)
      }
      const subject = page.packages.length > 0
        ? { kind: 'package', id: page.packages[0] }
        : { kind: 'item', id: page.items[0] }
      const opened = await send('Runtime.evaluate', {
        expression: `(() => {
          const subject = ${JSON.stringify(subject)}
          const attribute = subject.kind === 'package' ? 'data-plugin-package' : 'data-plugin-item'
          const card = document.querySelector('[' + attribute + '=' + JSON.stringify(subject.id) + ']')
          const button = card?.querySelector('button')
          button?.click()
          return button !== undefined
        })()`, returnByValue: true,
      }, sessionId)
      if (opened.result.value !== true) throw new Error(`T080 stage plugin-detail: card ${subject.id} was not actionable`)
      let detail
      for (let attempt = 0; attempt < 400; attempt += 1) {
        const rendered = await send('Runtime.evaluate', {
          expression: `(() => {
            const subject = ${JSON.stringify(subject)}
            const attribute = subject.kind === 'package' ? 'data-plugin-detail' : 'data-plugin-item-detail'
            const detail = document.querySelector('[' + attribute + ']')
            return { kind: subject.kind, id: detail?.getAttribute(attribute) ?? '', packageName: detail?.querySelector('[data-plugin-name]')?.textContent?.trim() ?? '' }
          })()`, returnByValue: true,
        }, sessionId)
        detail = rendered.result.value
        if (detail?.id === subject.id && (subject.kind === 'item' || detail.packageName === subject.id)) break
        await delay(25)
      }
      if (detail?.id !== subject.id || (subject.kind === 'package' && detail.packageName !== subject.id)) {
        throw new Error(`T080 stage plugin-detail: ${JSON.stringify({ subject, detail })}`)
      }
      let listRpc
      for (let attempt = 0; attempt < 200; attempt += 1) {
        const entry = record.rpc.findLast(candidate => new URL(candidate.url).pathname === '/api/pluginManager/listBundles')
        if (entry?.status === 200 && typeof entry.responseBody === 'string') { listRpc = entry; break }
        await delay(25)
      }
      if (!listRpc) throw new Error('T080 stage plugin-list: original pluginManager/listBundles RPC did not settle')
      let listRequest
      let listResponse
      try { listRequest = JSON.parse(listRpc.postData ?? '') } catch {}
      try { listResponse = JSON.parse(listRpc.responseBody ?? '') } catch {}
      if (listRequest?.method !== 'pluginManager/listBundles'
        || !hasId(listRequest.rpcId) || listResponse?.rpcId !== listRequest.rpcId
        || listResponse?.result?.ok !== true) throw new Error(`T080 stage plugin-list RPC: ${JSON.stringify({ listRequest, listResponse })}`)
      await send('Page.reload', {}, sessionId)
      let conversationRestored = false
      for (let attempt = 0; attempt < 600; attempt += 1) {
        const restored = await send('Runtime.evaluate', {
          expression: `document.querySelector('[data-sidebar-right-expand]') !== null`,
          returnByValue: true,
        }, sessionId)
        conversationRestored = restored.result.value === true
        if (conversationRestored) break
        await delay(25)
      }
      if (!conversationRestored) throw new Error('T080 stage plugin-return: reloaded official client did not restore its session shell')
      pluginUi = { panelClicked, initialPage, page, moreClicked, subject, detail, listRpc: { pathname: new URL(listRpc.url).pathname, status: listRpc.status, request: listRequest, response: listResponse }, lazyBefore: record.requests.filter(request => request.pathname === lazyPath).length }
    }
    if (verifyTerminalShell) {
      const terminalRpcStart = record.rpc.length
      const terminalFrameStart = record.frames.length
      const expand = await send('Runtime.evaluate', {
        expression: `(() => { const button = document.querySelector('[data-sidebar-right-expand]'); button?.click(); return button !== null })()`,
        returnByValue: true,
      }, sessionId)
      if (expand.result.value !== true) throw new Error('T079 stage terminal-guide: sidebar expand control is missing')
      let guideClicked = false
      for (let attempt = 0; attempt < 400; attempt += 1) {
        const clicked = await send('Runtime.evaluate', {
          expression: `(() => { const entry = document.querySelector('[data-sidebar-right-guide-entry="terminal"]'); const button = entry?.querySelector('button'); button?.click(); return button !== undefined })()`,
          returnByValue: true,
        }, sessionId)
        guideClicked = clicked.result.value === true
        if (guideClicked) break
        await delay(25)
      }
      if (!guideClicked) throw new Error('T079 stage terminal-guide: official Terminal entry did not render')
      const terminalIsReady = view => view?.input === true && view.disabled === false
        && !/Reading terminal environment|Starting|Connecting/i.test(view.text)
      let terminalReady
      for (let attempt = 0; attempt < 800; attempt += 1) {
        const view = await send('Runtime.evaluate', {
          expression: `(() => { const root = document.querySelector('[data-sidebar-terminal]'); const input = root?.querySelector('textarea[aria-label="Terminal"]'); return { exists: root !== null, input: input !== null, disabled: input?.disabled, text: root?.textContent ?? '', screen: root?.querySelector('.xterm-rows')?.textContent ?? '' } })()`,
          returnByValue: true,
        }, sessionId)
        terminalReady = view.result.value
        if (terminalIsReady(terminalReady)) break
        await delay(25)
      }
      if (!terminalIsReady(terminalReady)) throw new Error(`T079 stage terminal-create: ${JSON.stringify(terminalReady)}`)
      const marker = verifyPluginLazy ? 'T080' : 'T079'
      const command = `printf '${marker}-%s:%s\\n' SHELL "$DSH_SESSION_ID"`
      const focused = await send('Runtime.evaluate', {
        expression: `(() => { const input = document.querySelector('[data-sidebar-terminal] textarea[aria-label="Terminal"]'); input?.click(); input?.focus(); return { focused: document.activeElement === input, active: document.activeElement?.outerHTML, root: document.querySelector('[data-sidebar-terminal]')?.textContent } })()`,
        returnByValue: true,
      }, sessionId)
      if (focused.result.value?.focused !== true) throw new Error(`T079 stage terminal-input: ${JSON.stringify(focused.result.value)}`)
      const pressEnter = async () => {
        await send('Input.dispatchKeyEvent', { type: 'rawKeyDown', key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13 }, sessionId)
        await send('Input.dispatchKeyEvent', { type: 'char', key: 'Enter', code: 'Enter', text: '\r', unmodifiedText: '\r', windowsVirtualKeyCode: 13 }, sessionId)
        await send('Input.dispatchKeyEvent', { type: 'keyUp', key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13 }, sessionId)
      }
      await send('Input.insertText', { text: command }, sessionId)
      await pressEnter()
      let output
      for (let attempt = 0; attempt < 800; attempt += 1) {
        const view = await send('Runtime.evaluate', {
          expression: `(() => { const root = document.querySelector('[data-sidebar-terminal]'); return { screen: root?.querySelector('.xterm-rows')?.textContent ?? '', status: root?.textContent ?? '' } })()`,
          returnByValue: true,
        }, sessionId)
        output = view.result.value?.screen
        if (output?.includes(`${marker}-SHELL:${createdSessionId}`)) break
        await delay(25)
      }
      if (!output?.includes(`${marker}-SHELL:${createdSessionId}`)) throw new Error(`T079 stage terminal-output: ${JSON.stringify({ output, rpc: record.rpc.slice(terminalRpcStart).map(entry => entry.postData) })}`)
      await send('Input.insertText', { text: 'exit' }, sessionId)
      await pressEnter()
      let ended = false
      for (let attempt = 0; attempt < 400; attempt += 1) {
        const view = await send('Runtime.evaluate', {
          expression: `/Process exited \\(0\\)/.test(document.querySelector('[data-sidebar-terminal]')?.textContent ?? '')`,
          returnByValue: true,
        }, sessionId)
        ended = view.result.value === true
        if (ended) break
        await delay(25)
      }
      if (!ended) throw new Error('T079 stage terminal-close: process did not exit cleanly')
      const closed = await sendTracked('Runtime.evaluate', {
        expression: `new Promise(resolve => {
          const buttons = [...document.querySelectorAll('[data-dockkit-tab-close]')]
          const button = buttons.find(candidate => candidate.getClientRects().length > 0
            && /bash|terminal/i.test(candidate.closest('[data-dockkit-tab]')?.textContent ?? ''))
          if (button === undefined) return resolve(false)
          setTimeout(() => {
            button.click()
            resolve(true)
          }, 0)
        })`,
        awaitPromise: true,
        returnByValue: true,
      }, sessionId)
      if (closed.result.result.value !== true) throw new Error('T079 stage terminal-close: official tab close control is missing')
      const isTerminalAttach = frame => frame.direction === 'sent'
        && frame.value?.type === 'open' && frame.value?.endpoint === 'terminal/attach'
        && hasId(frame.requestId)
        && hasId(frame.value.streamId)
        && frame.value.payload?.args?.agentId === createdSessionId
      const attachOpen = record.frames.slice(terminalFrameStart).find(isTerminalAttach)
      if (!attachOpen) throw new Error('T079 stage terminal-close: missing identified attachment stream')
      const streamId = attachOpen.value.streamId
      let streamClosed = false
      for (let attempt = 0; attempt < 400; attempt += 1) {
        streamClosed = record.frames.slice(terminalFrameStart).some(frame => frame.requestId === attachOpen.requestId
          && frame.direction === 'sent' && frame.value?.type === 'cancel' && frame.value?.streamId === streamId)
        if (streamClosed) break
        await delay(25)
      }
      if (!streamClosed) throw new Error('T079 stage terminal-close: official UI did not cancel the attachment stream')
      let closeSettled = false
      for (let attempt = 0; attempt < 400; attempt += 1) {
        const close = record.rpc.slice(terminalRpcStart).find(entry => {
          try { return JSON.parse(entry.postData ?? '').method === 'terminal/close' } catch { return false }
        })
        closeSettled = close?.status === 200 && typeof close.responseBody === 'string'
        if (closeSettled) break
        await delay(25)
      }
      if (!closeSettled) throw new Error('T079 stage terminal-close: terminal/close did not settle')
      const rpc = []
      for (const entry of record.rpc.slice(terminalRpcStart)) {
        if (!new URL(entry.url).pathname.startsWith('/api/terminal/')) continue
        let request
        let response
        try { request = JSON.parse(entry.postData ?? '') } catch {}
        try { response = JSON.parse(entry.responseBody ?? '') } catch {}
        rpc.push({ pathname: new URL(entry.url).pathname, status: entry.status, request, response })
      }
      const streamFrames = record.frames.slice(terminalFrameStart).filter(frame => frame.requestId === attachOpen?.requestId
        && frame.value?.streamId === streamId)
      const closeBoundaryFrameIndex = streamFrames.findIndex(frame => frame.protocolSequence > closed.dispatchSequence)
      const boundaryIndex = closeBoundaryFrameIndex < 0 ? streamFrames.length : closeBoundaryFrameIndex
      streamFrames.splice(boundaryIndex, 0, {
        protocolSequence: closed.dispatchSequence,
        direction: 'browser', requestId: attachOpen?.requestId,
        value: {
          type: 'close-click-boundary', streamId,
          dispatchSequence: closed.dispatchSequence,
          acknowledgementSequence: closed.acknowledgementSequence,
          clicked: closed.result.result.value,
        },
      })
      terminalUi = { sessionId: createdSessionId, guideClicked, command, output, ended, closeClicked: closed.result.result.value, closeBoundaryFrameIndex: boundaryIndex, streamClosed, rpc, attachOpen, streamFrames }
      if (verifyPluginLazy) {
        const lazyPath = '/plugins/@deepseek-ai/dsh-client-ui-sidebar-terminal/client.terminal.js'
        const request = record.requests.findLast(candidate => candidate.pathname === lazyPath)
        if (!request || request.status !== 200) throw new Error(`T080 stage lazy-chunk: ${JSON.stringify(request)}`)
        const response = await send('Network.getResponseBody', { requestId: request.requestId }, sessionId)
        const bytes = response.base64Encoded ? Buffer.from(response.body, 'base64') : Buffer.from(response.body)
        pluginUi.lazyChunk = {
          url: request.url,
          pathname: request.pathname,
          status: request.status,
          mimeType: request.mimeType,
          byteLength: bytes.length,
          sha256: createHash('sha256').update(bytes).digest('hex'),
          countAfter: record.requests.filter(candidate => candidate.pathname === lazyPath).length,
          terminalMounted: terminalReady?.input === true,
        }
      }
    } else if (verifyWorkspaceFiles) {
      await send('Runtime.evaluate', {
        expression: `(() => {
          if (document.querySelector(${JSON.stringify(`[data-row-key="session:${createdSessionId}"]`)})) return false
          document.querySelector('[aria-label="Open sidebar"]')?.click()
          return true
        })()`,
        returnByValue: true,
      }, sessionId)
      let selectedSession = false
      for (let attempt = 0; attempt < 400; attempt += 1) {
        const selected = await send('Runtime.evaluate', {
          expression: `(() => {
            const row = document.querySelector(${JSON.stringify(`[data-row-key="session:${createdSessionId}"]`)})
            if (!row) {
              const id = ${JSON.stringify(directCreatedBody.workspace?.body?.result?.value?.workspace?.workspaceId ?? '')}
              document.querySelector('[data-row-key="workspace:' + CSS.escape(id) + '"]')?.click()
              return false
            }
            row?.querySelector('button')?.click()
            return row !== null
          })()`, returnByValue: true,
        }, sessionId)
        selectedSession = selected.result.value === true
        if (selectedSession) break
        await delay(25)
      }
      if (!selectedSession) {
        const diagnostic = await send('Runtime.evaluate', {
          expression: `({ text: document.body.innerText, rows: [...document.querySelectorAll('[data-row-key]')].map(node => node.getAttribute('data-row-key')), buttons: [...document.querySelectorAll('button')].map(node => node.getAttribute('aria-label')).filter(Boolean) })`,
          returnByValue: true,
        }, sessionId)
        throw new Error(`T077 stage session-select: ${JSON.stringify({ createdSessionId, directCreatedBody, request: createdRequest.postData, diagnostic: diagnostic.result.value })}`)
      }
    }
    let composerReady = false
    for (let attempt = 0; attempt < 600; attempt += 1) {
      const ready = await send('Runtime.evaluate', {
        expression: `document.querySelector(${JSON.stringify(`[data-conversation-session="${createdSessionId}"] [data-composer-input][contenteditable="true"]`)}) !== null`,
        returnByValue: true,
      }, sessionId)
      composerReady = ready.result.value === true
      if (composerReady) break
      await delay(25)
    }
    if (!composerReady) throw new Error(`T074 stage conversation: composer ${createdSessionId} did not mount`)
    if (verifyWorkspaceFiles) {
      await send('Runtime.evaluate', {
        expression: `(() => {
          const expand = document.querySelector('[data-sidebar-right-expand]')
          expand?.click()
          return expand !== null
        })()`, returnByValue: true,
      }, sessionId)
      let filesPage
      for (let attempt = 0; attempt < 400; attempt += 1) {
        const view = await send('Runtime.evaluate', {
          expression: `(() => ({
            picked: (() => { const entry = document.querySelector('[data-sidebar-right-guide-entry="files"]'); entry?.click(); return entry !== null })(),
            page: document.querySelector('[data-files-page]') !== null,
            root: document.querySelector('[data-files-page]')?.getAttribute('data-files-root'),
            text: document.querySelector('[data-files-page]')?.textContent ?? '',
            sidebar: document.querySelector('[data-sidebar-right-panel]')?.textContent ?? '',
          }))()`, returnByValue: true,
        }, sessionId)
        filesPage = view.result.value
        if (filesPage?.page) break
        await delay(25)
      }
      if (!filesPage?.page) throw new Error(`T077 stage workspace-page: official Files page did not open: ${JSON.stringify(filesPage)}`)
      await send('Runtime.evaluate', {
        expression: `document.querySelector('[data-files-reload]')?.click()`, returnByValue: true,
      }, sessionId)
      let directory
      for (let attempt = 0; attempt < 400; attempt += 1) {
        const view = await send('Runtime.evaluate', {
          expression: `(() => {
            const row = document.querySelector('[data-files-entry="directory"][data-files-path$="/t077-workspace"]')
            row?.querySelector('button')?.click()
            return { found: row !== null, text: row?.textContent ?? '' }
          })()`, returnByValue: true,
        }, sessionId)
        directory = view.result.value
        if (directory?.found) break
        await delay(25)
      }
      if (!directory?.found) {
        const workspaceRpc = record.rpc.filter(entry => entry.url.includes('workspaceFiles'))
        const workspaceBodies = []
        for (const entry of workspaceRpc) {
          try { workspaceBodies.push(JSON.parse((await send('Network.getResponseBody', { requestId: entry.requestId }, sessionId)).body)) } catch (error) { workspaceBodies.push(String(error)) }
        }
        const diagnostic = await send('Runtime.evaluate', {
          expression: `(() => ({ conversations: [...document.querySelectorAll('[data-conversation-session]')].map(node => ({ id: node.getAttribute('data-conversation-session'), hidden: node.hidden, display: getComputedStyle(node).display })), rows: [...document.querySelectorAll('[data-row-key^="session:"]')].map(node => node.getAttribute('data-row-key')) }))()`,
          returnByValue: true,
        }, sessionId)
        throw new Error(`T077 stage directory-list: fixture directory was not rendered: ${JSON.stringify({ filesPage, createdBody, postData: createdRequest.postData, diagnostic: diagnostic.result.value, workspaceRpc, workspaceBodies })}`)
      }
      let entries
      for (let attempt = 0; attempt < 400; attempt += 1) {
        const view = await send('Runtime.evaluate', {
          expression: `(() => ({
            text: document.querySelector('[data-files-entry="file"][data-files-path$="/t077-workspace/hello.txt"]')?.textContent ?? '',
            binary: document.querySelector('[data-files-entry="file"][data-files-path$="/t077-workspace/binary.bin"]')?.textContent ?? '',
          }))()`, returnByValue: true,
        }, sessionId)
        entries = view.result.value
        if (entries?.text && entries?.binary) break
        await delay(25)
      }
      if (!entries?.text || !entries?.binary) throw new Error(`T077 stage directory-list: official tree did not render both files: ${JSON.stringify(entries)}`)
      await send('Runtime.evaluate', {
        expression: `document.querySelector('[data-files-entry="file"][data-files-path$="/t077-workspace/hello.txt"] button')?.click()`,
        returnByValue: true,
      }, sessionId)
      let preview
      for (let attempt = 0; attempt < 400; attempt += 1) {
        const view = await send('Runtime.evaluate', {
          expression: `(() => ({
            text: document.querySelector('[data-sidebar-right-panel]')?.textContent ?? '',
            tabs: [...document.querySelectorAll('[data-sidebar-right-tab]')].map(node => node.getAttribute('data-sidebar-right-tab')),
          }))()`, returnByValue: true,
        }, sessionId)
        preview = view.result.value
        if (preview?.text?.includes('T077 workspace text')) break
        await delay(25)
      }
      if (!preview?.text?.includes('T077 workspace text')) throw new Error(`T077 stage text-preview: official preview did not render file content: ${JSON.stringify(preview)}`)
      const originalRpc = await send('Runtime.evaluate', {
        expression: `(async () => {
          const call = async (method, args) => {
            const rpcId = crypto.randomUUID()
            const response = await fetch('api/' + method, {
              method: 'POST', headers: { 'content-type': 'application/json' },
              body: JSON.stringify({ type: 'client-request', rpcId, method, payload: { args } }),
            })
            return { rpcId, status: response.status, body: await response.json() }
          }
          const callBytes = async (method, args) => {
            const rpcId = crypto.randomUUID()
            const response = await fetch('api/' + method, {
              method: 'POST', headers: { 'content-type': 'application/json' },
              body: JSON.stringify({ type: 'client-request', rpcId, method, payload: { args } }),
            })
            const form = await response.formData()
            const metadata = form.get('metadata')
            if (typeof metadata !== 'string') throw new Error('missing binary RPC metadata')
            const envelope = JSON.parse(metadata)
            const attachment = envelope.attachments?.[0]
            const blob = attachment === undefined ? undefined : form.get(attachment.part)
            if (!(blob instanceof Blob)) throw new Error('missing binary RPC attachment')
            return { rpcId, status: response.status, envelope, data: Array.from(new Uint8Array(await blob.arrayBuffer())) }
          }
          const scope = { workspaceFileScopeId: ${JSON.stringify(createdSessionId)} }
          return {
            textBytes: await callBytes('workspaceFiles/readBytes', { ...scope, path: 't077-workspace/hello.txt', options: {} }),
            binaryBytes: await callBytes('workspaceFiles/readBytes', { ...scope, path: 't077-workspace/binary.bin', options: {} }),
            missing: await call('workspaceFiles/read', { ...scope, path: 't077-workspace/missing.txt', range: {} }),
            unreadable: await call('workspaceFiles/read', { ...scope, path: 't077-workspace/binary.bin', range: {} }),
          }
        })()`, awaitPromise: true, returnByValue: true,
      }, sessionId)
      if (originalRpc.exceptionDetails !== undefined) throw new Error(originalRpc.exceptionDetails.exception?.description ?? originalRpc.exceptionDetails.text)
      const rpc = originalRpc.result.value
      const beforeText = 'T077 workspace text\nsecond line\n'
      const afterText = 'T077 workspace text after reload\nchanged on host\n'
      const expectedTextBytes = Array.from(new TextEncoder().encode(beforeText))
      const expectedBinaryBytes = [84, 48, 55, 55, 0, 98, 105, 110, 97, 114, 121, 255]
      const exactBytes = (actual, expected) => Array.isArray(actual) && actual.length === expected.length
        && actual.every((value, index) => value === expected[index])
      for (const [name, expected] of [['textBytes', expectedTextBytes], ['binaryBytes', expectedBinaryBytes]]) {
        const response = rpc[name]
        if (response?.status !== 200 || !hasId(response.rpcId)
          || response.envelope?.rpcId !== response.rpcId
          || response.envelope?.result?.ok !== true || !exactBytes(response.data, expected)) {
          throw new Error(`T077 stage byte-read: ${name} ${JSON.stringify(response)}`)
        }
      }
      if (rpc.missing?.body?.result?.ok !== false
        || rpc.missing.body.result.error?.code !== 'workspace-file/not-found') {
        throw new Error(`T077 stage missing-error: ${JSON.stringify(rpc.missing)}`)
      }
      if (rpc.unreadable?.body?.result?.ok !== false
        || rpc.unreadable.body.result.error?.code !== 'workspace-file/not-text') {
        throw new Error(`T077 stage unreadable-error: ${JSON.stringify(rpc.unreadable)}`)
      }
      let transfer
      let reloaded
      if (verifyFileTransfer) {
        const uploadSource = process.env.CORDIS_T078_UPLOAD_SOURCE
        const downloadDir = process.env.CORDIS_T078_DOWNLOAD_DIR
        if (!uploadSource || !downloadDir) throw new Error('T078 fixture paths are missing')
        const document = await send('DOM.getDocument', { depth: -1, pierce: true }, sessionId)
        const input = await send('DOM.querySelector', {
          nodeId: document.root.nodeId,
          selector: `[data-conversation-session="${createdSessionId}"] input[type="file"]`,
        }, sessionId)
        if (!input.nodeId) throw new Error('T078 stage upload-ui: official file input is missing')
        const uploadStart = record.rpc.length
        await send('DOM.setFileInputFiles', { nodeId: input.nodeId, files: [uploadSource] }, sessionId)
        let uploadRequest
        let uploadCompletion
        let uploadResponse
        let uploadRendered = false
        for (let attempt = 0; attempt < 600; attempt += 1) {
          uploadRequest = record.rpc.slice(uploadStart).find(entry =>
            new URL(entry.url).pathname === '/api/session/uploadFileBinary' && entry.status !== undefined)
          const rendered = await send('Runtime.evaluate', {
            expression: `document.querySelector(${JSON.stringify(`[data-conversation-session="${createdSessionId}"] [title="t078-upload.bin"]`)}) !== null`, returnByValue: true,
          }, sessionId)
          uploadRendered = rendered.result.value === true
          const completion = await send('Runtime.evaluate', {
            expression: `globalThis.__T078_UPLOAD_WORKER_MESSAGES__?.at(-1)`, returnByValue: true,
          }, sessionId)
          uploadCompletion = completion.result.value
          if (uploadCompletion?.kind === 'complete') {
            try { uploadResponse = JSON.parse(uploadCompletion.body) } catch {}
          }
          if (uploadRequest && uploadRendered && uploadResponse) break
          await delay(25)
        }
        const uploadBytes = [84, 48, 55, 56, 0, 117, 112, 108, 111, 97, 100, 255, 128]
        const uploadDigest = createHash('sha256').update(Buffer.from(uploadBytes)).digest('hex')
        const uploadUrl = uploadRequest === undefined ? undefined : new URL(uploadRequest.url)
        if (!uploadRendered || uploadRequest?.status !== 200
          || uploadUrl?.pathname !== '/api/session/uploadFileBinary'
          || uploadUrl.searchParams.get('sessionId') !== createdSessionId
          || uploadUrl.searchParams.get('name') !== 't078-upload.bin'
          || uploadCompletion?.status !== 200 || uploadResponse?.ok !== true
          || uploadResponse.value?.file?.attachmentId !== `sha256:${uploadDigest}`
          || uploadResponse.value.file.bytes !== uploadBytes.length) {
          const diagnostic = await send('Runtime.evaluate', {
            expression: `(() => { const node = document.querySelector(${JSON.stringify(`[data-conversation-session="${createdSessionId}"] [title="t078-upload.bin"]`)})?.closest('li, div'); return { text: node?.textContent, html: node?.outerHTML } })()`,
            returnByValue: true,
          }, sessionId)
          throw new Error(`T078 stage upload-ui: ${JSON.stringify({ uploadRequest, uploadCompletion, uploadResponse, uploadRendered, diagnostic: diagnostic.result.value, requests: record.requests.slice(-20), rpc: record.rpc.slice(uploadStart) })}`)
        }
        const storedPath = join(process.env.CORDIS_T078_DSH_HOME, 'attachments', 'v1', 'file-objects', uploadDigest.slice(0, 2), uploadDigest)
        const storedBytes = [...await readFile(storedPath)]
        if (!exactBytes(storedBytes, uploadBytes)) throw new Error('T078 stage host-storage: stored bytes differ')
        const uploadRequestCount = record.rpc.slice(uploadStart).filter(entry => {
          const url = new URL(entry.url)
          return url.pathname === '/api/session/uploadFileBinary'
            && url.searchParams.get('sessionId') === createdSessionId
            && url.searchParams.get('name') === 't078-upload.bin'
        }).length
        if (uploadRequestCount !== 1) throw new Error(`T078 stage upload-replay: ${uploadRequestCount} requests`)
        const filesAfterFailedReads = (await readdir(downloadDir)).filter(name => !name.endsWith('.crdownload'))
        if (filesAfterFailedReads.length !== 0) {
          throw new Error(`T078 stage failed-read: unexpected downloads ${JSON.stringify(filesAfterFailedReads)}`)
        }

        await send('Runtime.evaluate', {
          expression: `(() => {
            if (document.querySelector('[data-files-entry="file"][data-files-path$="/t077-workspace/binary.bin"]') === null) {
              document.querySelector('[data-files-navigator-toggle]')?.click()
            }
          })()`, returnByValue: true,
        }, sessionId)
        for (let attempt = 0; attempt < 400; attempt += 1) {
          const visible = await send('Runtime.evaluate', {
            expression: `document.querySelector('[data-files-entry="file"][data-files-path$="/t077-workspace/binary.bin"]') !== null`,
            returnByValue: true,
          }, sessionId)
          if (visible.result.value === true) break
          await delay(25)
        }
        const binaryButton = await send('Runtime.evaluate', {
          expression: `(() => {
            const button = document.querySelector('[data-files-entry="file"][data-files-path$="/t077-workspace/binary.bin"] button')
            const box = button?.getBoundingClientRect()
            return box ? { x: box.left + box.width / 2, y: box.top + box.height / 2 } : null
          })()`, returnByValue: true,
        }, sessionId)
        if (!binaryButton.result.value) throw new Error('T078 stage download-ui: binary file row is missing')
        const { x, y } = binaryButton.result.value
        const downloadRpcStart = record.rpc.length
        const downloadEventStart = downloadEvents.length
        await send('Input.dispatchMouseEvent', { type: 'mousePressed', x, y, button: 'right', clickCount: 1 }, sessionId)
        await send('Input.dispatchMouseEvent', { type: 'mouseReleased', x, y, button: 'right', clickCount: 1 }, sessionId)
        let downloadClicked = false
        for (let attempt = 0; attempt < 200; attempt += 1) {
          if (attempt > 0 && attempt % 20 === 0) {
            await send('Input.dispatchMouseEvent', { type: 'mousePressed', x, y, button: 'right', clickCount: 1 }, sessionId)
            await send('Input.dispatchMouseEvent', { type: 'mouseReleased', x, y, button: 'right', clickCount: 1 }, sessionId)
          }
          const clicked = await send('Runtime.evaluate', {
            expression: `(() => { const item = [...document.querySelectorAll('[role="menuitem"]')].find(node => node.textContent?.trim() === 'Download' && node.getClientRects().length > 0 && node.closest('[role="menu"]') !== null); item?.click(); return item !== undefined })()`,
            returnByValue: true,
          }, sessionId)
          if (clicked.result.value === true) {
            for (let wait = 0; wait < 20; wait += 1) {
              downloadClicked = record.rpc.slice(downloadRpcStart)
                .some(entry => new URL(entry.url).pathname === '/api/workspaceFiles/readBytes')
              if (downloadClicked) break
              await delay(25)
            }
          }
          if (downloadClicked) break
          await delay(25)
        }
        let downloadedName
        let downloadedBytes
        let downloadWillBegin
        let downloadCompleted
        for (let attempt = 0; attempt < 400; attempt += 1) {
          const names = (await readdir(downloadDir)).filter(name => !name.endsWith('.crdownload'))
          const events = downloadEvents.slice(downloadEventStart)
          downloadWillBegin = events.find(entry => entry.method === 'Browser.downloadWillBegin'
            && entry.suggestedFilename === 'binary.bin'
            && hasId(entry.guid))
          downloadCompleted = downloadWillBegin === undefined ? undefined : events.find(entry =>
            entry.method === 'Browser.downloadProgress'
            && entry.guid === downloadWillBegin.guid
            && entry.state === 'completed')
          if (names.length === 1) {
            downloadedName = names[0]
            downloadedBytes = [...await readFile(join(downloadDir, downloadedName))]
            if (downloadWillBegin !== undefined && downloadCompleted !== undefined) break
          }
          await delay(25)
        }
        if (!downloadClicked || downloadedName !== 'binary.bin' || !exactBytes(downloadedBytes, expectedBinaryBytes)
          || downloadWillBegin?.suggestedFilename !== 'binary.bin' || downloadCompleted === undefined) {
          throw new Error(`T078 stage download-ui: ${JSON.stringify({ downloadClicked, downloadedName, downloadedBytes, downloadWillBegin, downloadCompleted })}`)
        }
        const downloadDigest = createHash('sha256').update(Buffer.from(downloadedBytes)).digest('hex')
        const downloadedInfo = await stat(join(downloadDir, downloadedName))
        const downloadBaseline = {
          guid: downloadWillBegin.guid,
          willBegin: downloadWillBegin,
          completed: downloadCompleted,
          file: { dev: Number(downloadedInfo.dev), ino: Number(downloadedInfo.ino), size: downloadedInfo.size,
            mtimeMs: downloadedInfo.mtimeMs, digest: downloadDigest },
        }

        for (let attempt = 0; attempt < 100; attempt += 1) {
          const active = await send('Runtime.evaluate', {
            expression: `[...document.querySelectorAll('[role="menuitem"]')].some(node => node.textContent?.trim() === 'Download' && node.closest('[role="menu"]') !== null)`,
            returnByValue: true,
          }, sessionId)
          if (active.result.value === false) break
          await delay(10)
        }
        await send('Input.dispatchMouseEvent', { type: 'mousePressed', x, y, button: 'right', clickCount: 1 }, sessionId)
        await send('Input.dispatchMouseEvent', { type: 'mouseReleased', x, y, button: 'right', clickCount: 1 }, sessionId)
        let failureMenu
        for (let attempt = 0; attempt < 200; attempt += 1) {
          const menu = await send('Runtime.evaluate', {
            expression: `(() => {
              const item = [...document.querySelectorAll('[role="menuitem"]')].find(node => node.textContent?.trim() === 'Download' && node.getClientRects().length > 0 && node.closest('[role="menu"]') !== null)
              if (item === undefined) return null
              const box = item.getBoundingClientRect()
              return { text: item.textContent?.trim(), disabled: item.getAttribute('aria-disabled') === 'true', x: box.left + box.width / 2, y: box.top + box.height / 2 }
            })()`,
            returnByValue: true,
          }, sessionId)
          failureMenu = menu.result.value
          if (failureMenu) break
          await delay(25)
        }
        if (failureMenu?.text !== 'Download' || failureMenu.disabled) {
          throw new Error(`T078 stage failed-download-menu: ${JSON.stringify(failureMenu)}`)
        }
        const binaryPath = join(process.env.CORDIS_T077_WORKSPACE_ROOT, 't077-workspace', 'binary.bin')
        const restoreToken = randomUUID()
        const unavailableSource = fixtureMovePath(binaryPath, restoreToken)
        const failureRpcStart = record.rpc.length
        const failureDownloadEventStart = downloadEvents.length
        const hostPid = Number(process.env.CORDIS_T078_HOST_PID)
        if (!Number.isSafeInteger(hostPid) || hostPid <= 1) throw new Error('T078 stage failed-download-host: invalid Host pid')
        const restoreWatchdog = await startFixtureRestoreWatchdog(binaryPath, unavailableSource, restoreToken, hostPid)
        let failureClicked
        let failureAlerts = []
        let failureRequest
        let failureRequestEnvelope
        let failureResponseEnvelope
        let failureError
        let failureDownloadEvents = []
        let filesAfterFailure = []
        let bytesAfterFailure
        let failureFile
        let moved = false
        let primaryFailure
        try {
          process.kill(hostPid, 'SIGSTOP')
          try {
            await rename(binaryPath, unavailableSource)
            moved = true
            await send('Input.dispatchMouseEvent', { type: 'mousePressed', x: failureMenu.x, y: failureMenu.y, button: 'left', clickCount: 1 }, sessionId)
            await send('Input.dispatchMouseEvent', { type: 'mouseReleased', x: failureMenu.x, y: failureMenu.y, button: 'left', clickCount: 1 }, sessionId)
            let selected = false
            for (let attempt = 0; attempt < 100; attempt += 1) {
              const visible = await send('Runtime.evaluate', {
                expression: `[...document.querySelectorAll('[role="menuitem"]')].some(node => node.textContent?.trim() === 'Download' && node.getClientRects().length > 0 && node.closest('[role="menu"]') !== null)`,
                returnByValue: true,
              }, sessionId)
              selected = visible.result.value === false
              if (selected) break
              await delay(10)
            }
            failureClicked = { result: { value: selected } }
          } finally {
            process.kill(hostPid, 'SIGCONT')
          }
          for (let attempt = 0; attempt < 400; attempt += 1) {
            const alerts = await send('Runtime.evaluate', {
              expression: `[...document.querySelectorAll('[role="alert"]')].filter(node => node.getClientRects().length > 0).map(node => node.textContent?.trim() ?? '')`,
              returnByValue: true,
            }, sessionId)
            failureAlerts = alerts.result.value
            failureRequest = record.rpc.slice(failureRpcStart).find(entry => new URL(entry.url).pathname === '/api/workspaceFiles/readBytes')
            try { failureRequestEnvelope = JSON.parse(failureRequest?.postData ?? '') } catch {}
            try { failureResponseEnvelope = JSON.parse(failureRequest?.responseBody ?? '') } catch {}
            failureError = failureResponseEnvelope?.result?.error
            if (failureAlerts.includes('Could not save. Check the source and destination, then retry.')
              && failureRequest?.status !== undefined && failureError) break
            await delay(25)
          }
          filesAfterFailure = (await readdir(downloadDir)).filter(name => !name.endsWith('.crdownload'))
          bytesAfterFailure = filesAfterFailure.length === 1 ? [...await readFile(join(downloadDir, filesAfterFailure[0]))] : undefined
          const currentInfo = filesAfterFailure.length === 1 ? await stat(join(downloadDir, filesAfterFailure[0])) : undefined
          failureFile = currentInfo === undefined ? undefined : {
            dev: Number(currentInfo.dev), ino: Number(currentInfo.ino), size: currentInfo.size,
            mtimeMs: currentInfo.mtimeMs,
            digest: createHash('sha256').update(Buffer.from(bytesAfterFailure)).digest('hex'),
          }
          failureDownloadEvents = downloadEvents.slice(failureDownloadEventStart)
          const args = failureRequestEnvelope?.payload?.args
          const options = args?.options
          const envelopeExact = failureRequestEnvelope?.type === 'client-request'
            && hasId(failureRequestEnvelope.rpcId)
            && failureRequestEnvelope.method === 'workspaceFiles/readBytes'
            && JSON.stringify(Object.keys(args ?? {}).sort()) === JSON.stringify(['options', 'path', 'workspaceFileScopeId'])
            && args?.workspaceFileScopeId === createdSessionId
            && args?.path === binaryPath
            && options !== null && typeof options === 'object' && Object.keys(options).length === 0
            && failureResponseEnvelope?.type === 'server-response'
            && failureResponseEnvelope?.rpcId === failureRequestEnvelope.rpcId
            && failureResponseEnvelope?.result?.ok === false
            && failureResponseEnvelope.result.error?.code === 'workspace-file/not-found'
            && failureResponseEnvelope.result.error.details?.path === binaryPath
          const fileUnchanged = failureFile?.dev === downloadBaseline.file.dev
            && failureFile.ino === downloadBaseline.file.ino
            && failureFile.size === downloadBaseline.file.size
            && failureFile.mtimeMs === downloadBaseline.file.mtimeMs
            && failureFile.digest === downloadBaseline.file.digest
          if (failureClicked.result.value !== true || failureRequest?.status !== 200 || !envelopeExact
            || !failureAlerts.includes('Could not save. Check the source and destination, then retry.')
            || failureAlerts.some(text => /Download started|Download complete/i.test(text))
            || failureDownloadEvents.some(entry => entry.method === 'Browser.downloadWillBegin'
              || entry.method === 'Browser.downloadProgress' && entry.state === 'completed')
            || filesAfterFailure.length !== 1 || !exactBytes(bytesAfterFailure, expectedBinaryBytes) || !fileUnchanged) {
            throw new Error(`T078 stage failed-download: ${JSON.stringify({ failureMenu, failureClicked: failureClicked.result.value, failureAlerts, failureRequest, failureRequestEnvelope, failureResponseEnvelope, failureDownloadEvents, downloadBaseline, failureFile, filesAfterFailedReads, filesAfterFailure, bytesAfterFailure })}`)
          }
        } catch (error) {
          primaryFailure = error
          throw error
        } finally {
          let cleanupFailure
          if (moved) {
            try { await restoreFileFixture(binaryPath, unavailableSource, restoreToken) } catch (error) { cleanupFailure = error }
          }
          try { await restoreWatchdog.cancelAndWait() } catch (error) {
            cleanupFailure = cleanupFailure === undefined ? error
              : new AggregateError([cleanupFailure, error], 'T078 fixture restoration and watchdog shutdown both failed', { cause: cleanupFailure })
          }
          if (cleanupFailure !== undefined) {
            if (primaryFailure !== undefined) throw new AggregateError([primaryFailure, cleanupFailure], 'T078 failure and fixture cleanup both failed', { cause: primaryFailure })
            throw cleanupFailure
          }
        }
        await send('Page.reload', {}, sessionId)
        let reloadReady = false
        for (let attempt = 0; attempt < 600; attempt += 1) {
          const ready = await send('Runtime.evaluate', {
            expression: `globalThis.__ModuleLoader__?.mode === 'live' && document.querySelector(${JSON.stringify(`[data-conversation-session="${createdSessionId}"]`)}) !== null`,
            returnByValue: true,
          }, sessionId)
          reloadReady = ready.result.value === true
          if (reloadReady) break
          await delay(25)
        }
        if (!reloadReady) throw new Error('T078 stage reload-persistence: session did not become ready')
        const reloadRead = await send('Runtime.evaluate', {
          expression: `(async () => {
            const rpcId = crypto.randomUUID()
            const response = await fetch('api/workspaceFiles/readBytes', {
              method: 'POST', headers: { 'content-type': 'application/json' },
              body: JSON.stringify({ type: 'client-request', rpcId, method: 'workspaceFiles/readBytes', payload: { args: {
                workspaceFileScopeId: ${JSON.stringify(createdSessionId)}, path: 't077-workspace/binary.bin', options: {},
              } } }),
            })
            const form = await response.formData()
            const envelope = JSON.parse(form.get('metadata'))
            const attachment = envelope.attachments?.[0]
            const blob = attachment === undefined ? undefined : form.get(attachment.part)
            return {
              rpcId, method: 'workspaceFiles/readBytes',
              args: { workspaceFileScopeId: ${JSON.stringify(createdSessionId)}, path: 't077-workspace/binary.bin', options: {} },
              status: response.status, envelope,
              data: blob instanceof Blob ? Array.from(new Uint8Array(await blob.arrayBuffer())) : undefined,
            }
          })()`, awaitPromise: true, returnByValue: true,
        }, sessionId)
        if (reloadRead.exceptionDetails !== undefined
          || reloadRead.result.value?.status !== 200
          || !hasId(reloadRead.result.value.rpcId)
          || reloadRead.result.value.envelope?.rpcId !== reloadRead.result.value.rpcId
          || reloadRead.result.value.envelope?.result?.ok !== true
          || !exactBytes(reloadRead.result.value.data, expectedBinaryBytes)) {
          throw new Error(`T078 stage reload-persistence: ${JSON.stringify({ reloadReady, reloadRead })}`)
        }
        transfer = {
          upload: { request: uploadRequest, requestCount: uploadRequestCount, completion: uploadCompletion, response: uploadResponse, rendered: uploadRendered, storedBytes },
          download: { clicked: downloadClicked, name: downloadedName, bytes: downloadedBytes, digest: downloadDigest, baseline: downloadBaseline },
          failure: { menu: failureMenu, clicked: failureClicked.result.value, alerts: failureAlerts,
            request: failureRequest, requestEnvelope: failureRequestEnvelope, responseEnvelope: failureResponseEnvelope,
            sourcePath: binaryPath, downloadEvents: failureDownloadEvents, file: failureFile, error: failureError,
            missing: rpc.missing, unreadable: rpc.unreadable, filesBeforeDownload: filesAfterFailedReads,
            filesAfterDownload: filesAfterFailure, bytesAfterDownload: bytesAfterFailure },
          reload: { ready: reloadReady, read: reloadRead.result.value },
          digest: uploadDigest,
        }
      } else {
      const workspaceRoot = process.env.CORDIS_T077_WORKSPACE_ROOT
      const helloPath = join(workspaceRoot, 't077-workspace', 'hello.txt')
      const replacement = `${helloPath}.t077-${process.pid}`
      await writeFile(replacement, afterText)
      await rename(replacement, helloPath)
      const reloadRpcStart = record.rpc.length
      const reloadControl = (await send('Runtime.evaluate', {
        expression: `(() => {
          const button = document.querySelector('[data-textpreview-tool="reload"]')
          button?.click()
          return button !== null
        })()`, returnByValue: true,
      }, sessionId)).result.value
      if (!reloadControl) {
        throw new Error('T077 stage reload: official text-preview reload control unavailable')
      }
      let reloadRequest
      let reloadResponse
      for (let attempt = 0; attempt < 400; attempt += 1) {
        const view = await send('Runtime.evaluate', {
          expression: `(() => ({
            control: ${JSON.stringify(reloadControl)},
            text: document.querySelector('[data-sidebar-right-panel]')?.textContent ?? '',
          }))()`, returnByValue: true,
        }, sessionId)
        reloaded = view.result.value
        reloadRequest = record.rpc.slice(reloadRpcStart).find(entry => {
          if (new URL(entry.url).pathname !== '/api/workspaceFiles/read' || entry.status === undefined) return false
          try {
            const request = JSON.parse(entry.postData)
            return request.method === 'workspaceFiles/read' && hasId(request.rpcId)
              && request.payload?.args?.workspaceFileScopeId === createdSessionId
              && request.payload?.args?.path === 't077-workspace/hello.txt'
          } catch { return false }
        })
        if (reloadRequest && reloaded?.text?.includes(afterText.trimEnd())
          && !reloaded.text.includes(beforeText.trimEnd())) {
          const body = await send('Network.getResponseBody', { requestId: reloadRequest.requestId }, sessionId)
          reloadResponse = JSON.parse(body.body)
          break
        }
        await delay(25)
      }
      if (!reloadRequest || reloadResponse?.rpcId !== JSON.parse(reloadRequest.postData).rpcId
        || reloadResponse?.result?.ok !== true || reloadResponse.result.value?.text !== afterText.trimEnd()
        || reloadResponse.result.value.text.includes(beforeText.trimEnd())) {
        throw new Error(`T077 stage reload-correlation: ${JSON.stringify({ reloadRequest, reloadResponse, reloaded })}`)
      }
      reloaded.request = JSON.parse(reloadRequest.postData)
      reloaded.response = reloadResponse
      reloaded.beforeDigest = createHash('sha256').update(Buffer.from(rpc.textBytes.data)).digest('hex')
      reloaded.afterDigest = createHash('sha256').update(await readFile(helloPath)).digest('hex')
      }
      workspaceUi = { sessionId: createdSessionId, create: { status: createdRequest.status, body: createdBody }, filesPage, directory, entries, preview, rpc, reloaded, transfer }
    } else {
    const promptText = verifyInteraction ? 'T081 ask one question' : 'T074 browser prompt'
    const promptRpcStart = record.rpc.length
    const streamFrameStart = record.frames.length
    const findPromptRequest = () => record.rpc.slice(promptRpcStart).find(entry =>
      new URL(entry.url).pathname === '/api/session/prompt' && entry.status !== undefined)
    const focused = await send('Runtime.evaluate', {
      expression: `(() => {
        const root = document.querySelector(${JSON.stringify(`[data-conversation-session="${createdSessionId}"]`)})
        const composer = root?.querySelector('[data-composer-input][contenteditable="true"]')
        if (!composer) return { composer: false, send: false }
        composer.focus()
        return {
          composer: true,
          active: document.activeElement === composer,
          html: composer.outerHTML,
          inert: [...document.querySelectorAll('[inert]')].map(node => node.outerHTML.slice(0, 200)),
          dialogs: [...document.querySelectorAll('[role="dialog"]')].map(node => ({ text: node.textContent, html: node.outerHTML.slice(0, 500) })),
        }
      })()`,
      returnByValue: true,
    }, sessionId)
    if (focused.result.value?.active !== true) throw new Error('T074 stage prompt: composer was unavailable')
    await send('Input.insertText', { text: promptText }, sessionId)
    let submitted
    for (let attempt = 0; attempt < 200; attempt += 1) {
      submitted = await send('Runtime.evaluate', {
        expression: `(() => {
          const root = document.querySelector(${JSON.stringify(`[data-conversation-session="${createdSessionId}"]`)})
          const composer = root?.querySelector('[data-composer-input][contenteditable="true"]')
          const sendButton = [...(root?.querySelectorAll('button') ?? [])]
            .find(button => button.getAttribute('aria-label') === 'Send message')
          if (!sendButton || sendButton.disabled || composer?.textContent !== ${JSON.stringify(promptText)}) {
            return { ready: false, text: composer?.textContent, disabled: sendButton?.disabled }
          }
          sendButton.click()
          return { ready: true, text: composer.textContent, disabled: false }
        })()`, returnByValue: true,
      }, sessionId)
      if (submitted.result.value?.ready === true) break
      await delay(25)
    }
    if (submitted?.result.value?.ready !== true) throw new Error(`T074 stage prompt: official composer did not accept text: ${JSON.stringify(submitted?.result.value)}`)
    const submitDiagnostic = await send('Runtime.evaluate', {
      expression: `(() => {
        const root = document.querySelector(${JSON.stringify(`[data-conversation-session="${createdSessionId}"]`)})
        const composer = root?.querySelector('[data-composer-input][contenteditable="true"]')
        const sendButton = [...(root?.querySelectorAll('button') ?? [])]
          .find(button => button.getAttribute('aria-label') === 'Send message')
        return { composerText: composer?.textContent, sendDisabled: sendButton?.disabled, rootText: root?.textContent }
      })()`, returnByValue: true,
    }, sessionId)
    if (verifyInteraction) {
      let promptRequest
      let pending
      for (let attempt = 0; attempt < 400; attempt += 1) {
        const view = await send('Runtime.evaluate', {
          expression: `(() => {
            const root = document.querySelector(${JSON.stringify(`[data-conversation-session="${createdSessionId}"]`)})
            const card = root?.querySelector('[data-question-key]')
            return {
              key: card?.getAttribute('data-question-key'),
              text: card?.textContent ?? '',
              question: card?.querySelector('h2')?.textContent?.trim() ?? '',
              option: !!card?.querySelector('button[role="radio"][aria-label="Proceed"]'),
            }
          })()`, returnByValue: true,
        }, sessionId)
        pending = view.result.value
        promptRequest = findPromptRequest()
        if (promptRequest && pending?.key && pending.question === 'Continue with T081?' && pending.option) break
        await delay(25)
      }
      if (!promptRequest || !hasId(pending?.key) || pending.question !== 'Continue with T081?' || pending.option !== true) {
        const diagnostic = await send('Runtime.evaluate', {
          expression: `({ body: document.body.innerText, entries: globalThis.__ModuleLoader__?.entries?.state?.getSnapshot?.() })`,
          returnByValue: true,
        }, sessionId)
        throw new Error(`T081 stage interaction-visible: ${JSON.stringify({ pending, promptRequest, submitDiagnostic: submitDiagnostic.result.value, diagnostic: diagnostic.result.value, frames: record.frames.slice(-50) })}`)
      }
      const selected = await send('Runtime.evaluate', {
        expression: `(() => {
          const root = document.querySelector(${JSON.stringify(`[data-conversation-session="${createdSessionId}"]`)})
          const card = root?.querySelector('[data-question-key]')
          const option = card?.querySelector('button[role="radio"][aria-label="Proceed"]')
          option?.click()
          return { key: card?.getAttribute('data-question-key'), optionClicked: !!option }
        })()`, returnByValue: true,
      }, sessionId)
      if (selected.result.value?.optionClicked !== true || selected.result.value.key !== pending.key) {
        throw new Error(`T081 stage interaction-select: ${JSON.stringify(selected.result.value)}`)
      }
      let answered
      for (let attempt = 0; attempt < 200; attempt += 1) {
        answered = await send('Runtime.evaluate', {
          expression: `(() => {
            const root = document.querySelector(${JSON.stringify(`[data-conversation-session="${createdSessionId}"]`)})
            const card = root?.querySelector('[data-question-key]')
            const option = card?.querySelector('button[role="radio"][aria-label="Proceed"]')
            const submit = [...(card?.querySelectorAll('footer button') ?? [])]
              .find(button => button.textContent?.trim() === 'Submit')
            if (option?.getAttribute('aria-checked') !== 'true' || submit?.disabled !== false) {
              return { ready: false, checked: option?.getAttribute('aria-checked'), submitDisabled: submit?.disabled }
            }
            submit.click()
            return { ready: true, checked: option.getAttribute('aria-checked') }
          })()`, returnByValue: true,
        }, sessionId)
        if (answered.result.value?.ready === true) break
        await delay(25)
      }
      if (answered?.result.value?.ready !== true) {
        throw new Error(`T081 stage interaction-answer: ${JSON.stringify(answered?.result.value)}`)
      }
      let settled
      for (let attempt = 0; attempt < 1200; attempt += 1) {
        const view = await send('Runtime.evaluate', {
          expression: `(() => {
            const root = document.querySelector(${JSON.stringify(`[data-conversation-session="${createdSessionId}"]`)})
            const text = root?.textContent ?? ''
            return {
              pending: root?.querySelector('[data-question-key]') !== null,
              reply: text.includes('T074 model reply'),
              question: text.includes('Continue with T081?'),
              answer: text.includes('Proceed'),
              text,
            }
          })()`, returnByValue: true,
        }, sessionId)
        settled = view.result.value
        if (!settled?.pending && settled?.reply && settled.question && settled.answer) break
        await delay(25)
      }
      if (settled?.pending || !settled?.reply || !settled?.question || !settled?.answer) {
        throw new Error(`T081 stage interaction-settle: ${JSON.stringify(settled)}`)
      }
      const promptResponse = await send('Network.getResponseBody', { requestId: promptRequest.requestId }, sessionId)
      const promptBody = JSON.parse(promptResponse.body)
      const promptEnvelope = JSON.parse(promptRequest.postData)
      const promptRpcId = promptEnvelope.payload?.args?.request?.requestId
      if (!hasId(promptRpcId)) throw new Error('session/prompt omitted the request identity')
      const muxSocket = [...record.sockets.values()].find(entry => entry.url.endsWith('/api/remote.mux'))
      const sessionStream = record.frames.find(frame => frame.direction === 'sent' && frame.requestId === muxSocket?.requestId
        && frame.value?.type === 'open' && frame.value?.endpoint === 'session/follow'
        && frame.value?.payload?.args?.request?.address?.sessionId === createdSessionId)
      const frames = selectSessionStreamFrames(record.frames.slice(streamFrameStart).filter(frame => frame.direction === 'received'), {
        socketRequestId: muxSocket?.requestId, streamId: sessionStream?.value?.streamId,
      })
      const objects = []
      const visit = value => {
        if (value === null || typeof value !== 'object') return
        objects.push(value)
        for (const child of Array.isArray(value) ? value : Object.values(value)) visit(child)
      }
      for (const frame of frames) visit(frame.value)
      const toolCall = objects.find(value => value.type === 'tool/call' && value.data?.name === 'ask_user_question')
      const toolResult = objects.find(value => value.type === 'tool/result'
        && hasId(toolCall?.data?.callId) && value.data?.message?.source?.callId === toolCall.data.callId)
      const answerPayload = toolResult?.data?.message?.content?.find(block => block.type === 'text')?.text
      let answer
      try { answer = JSON.parse(answerPayload ?? '') } catch {}
      if (promptBody?.result?.ok !== true || !toolCall || !toolResult
        || answer?.answers?.[0]?.id !== 'confirm' || answer.answers[0].selected?.[0] !== 'Proceed') {
        throw new Error(`T081 stage interaction-journal: ${JSON.stringify({ promptBody, toolCall, toolResult, answer })}`)
      }
      interactionUi = {
        sessionId: createdSessionId,
        promptRpcId,
        prompt: { status: promptRequest.status, body: promptBody },
        pending,
        answered: {
          key: selected.result.value.key,
          optionClicked: selected.result.value.optionClicked,
          submitClicked: answered.result.value.ready,
          checked: answered.result.value.checked,
        },
        settled: { pending: settled.pending, reply: settled.reply, question: settled.question, answer: settled.answer },
        streamId: sessionStream?.value?.streamId,
        call: { seq: toolCall.seq, callId: toolCall.data.callId, name: toolCall.data.name, arguments: toolCall.data.arguments },
        result: { seq: toolResult.seq, callId: toolResult.data.message.source.callId, isError: toolResult.data.message.isError, answer },
      }
    } else {
    let promptRequest
    let rendered
    for (let attempt = 0; attempt < 1200; attempt += 1) {
      promptRequest = findPromptRequest()
      const view = await send('Runtime.evaluate', {
        expression: `(() => {
          const root = document.querySelector(${JSON.stringify(`[data-conversation-session="${createdSessionId}"]`)})
          const text = root?.textContent ?? ''
          return {
            text,
            prompt: text.includes(${JSON.stringify('T074 browser prompt')}),
            reply: text.includes('T074 model reply'),
            replyCount: text.split('T074 model reply').length - 1,
          }
        })()`,
        returnByValue: true,
      }, sessionId)
      rendered = view.result.value
      if (promptRequest && rendered?.prompt && (verifyPromptReceipt || rendered?.reply)) break
      await delay(25)
    }
    if (!promptRequest) throw new Error('T074 stage prompt: official UI did not complete session/prompt')
    const promptResponse = await send('Network.getResponseBody', { requestId: promptRequest.requestId }, sessionId)
    const promptBody = JSON.parse(promptResponse.body)
    if (promptBody?.result?.ok !== true || !rendered?.prompt
      || (verifySessionReply && !rendered?.reply)) {
      throw new Error(`T074 stage history: ${JSON.stringify({ promptBody, rendered })}`)
    }
    await send('Runtime.evaluate', {
      expression: `document.querySelector('[aria-label="Open sidebar"]')?.click()`,
      returnByValue: true,
    }, sessionId)
    for (let attempt = 0; attempt < 200; attempt += 1) {
      const ready = await send('Runtime.evaluate', {
        expression: `document.querySelector('[role="tree"]') !== null`,
        returnByValue: true,
      }, sessionId)
      if (ready.result.value) break
      await delay(10)
    }
    const listed = await send('Runtime.evaluate', {
      expression: `(() => {
        const tree = document.querySelector('[role="tree"]')
        const row = tree?.querySelector(${JSON.stringify(`[data-row-key="session:${createdSessionId}"]`)})
        return { exists: tree !== null, text: tree?.textContent ?? '', sessionId: row?.getAttribute('data-row-key')?.slice(8) }
      })()`,
      returnByValue: true,
    }, sessionId)
    const muxSocket = [...record.sockets.values()].find(entry => entry.url.endsWith('/api/remote.mux'))
    const promptEnvelope = JSON.parse(promptRequest.postData)
    const promptRpcId = promptEnvelope.payload?.args?.request?.requestId
    if (!hasId(promptRpcId)) throw new Error('session/prompt omitted the request identity')
    const sessionStream = record.frames.find(frame =>
      frame.direction === 'sent' && frame.requestId === muxSocket?.requestId
      && frame.value?.type === 'open' && frame.value?.endpoint === 'session/follow'
      && frame.value?.payload?.args?.request?.address?.sessionId === createdSessionId)
    const decoyStreamId = `decoy-${sessionStream?.value?.streamId ?? 'missing'}`
    const decoyFrame = {
      direction: 'received', requestId: muxSocket?.requestId,
      value: { type: 'item', streamId: decoyStreamId, value: {
        source: { rpcId: promptRpcId }, type: 'text-delta', text: 'T074 model reply',
      } },
    }
    const streamFrameCandidates = [decoyFrame, ...record.frames.slice(streamFrameStart)]
      .filter(frame => frame.direction === 'received' && frame.requestId === muxSocket?.requestId)
    const streamFrames = selectSessionStreamFrames(streamFrameCandidates, {
      socketRequestId: muxSocket?.requestId,
      streamId: sessionStream?.value?.streamId,
    })
    const candidateDecoyCount = streamFrameCandidates
      .filter(frame => frame.value?.streamId === decoyStreamId).length
    const selectedDecoyCount = streamFrames
      .filter(frame => frame.value?.streamId === decoyStreamId).length
    const objects = []
    const visit = value => {
      if (value === null || typeof value !== 'object') return
      objects.push(value)
      for (const child of Array.isArray(value) ? value : Object.values(value)) visit(child)
    }
    for (const frame of streamFrames) visit(frame.value)
    const durablePrompt = objects.find(value =>
      value?.source?.kind === 'user' && value.source.rpcId === promptRpcId)
    const promptObserved = durablePrompt !== undefined
    const deltas = objects.filter(value => value.type === 'text-delta').map(value => value.text)
    const usage = objects.find(value => value.type === 'usage')?.usage
    const finish = objects.find(value => value.type === 'finish')?.reason
    const assistantMessageCount = objects.filter(value => value?.type === 'assistant/message').length
    const stream = {
      socketRequestId: muxSocket?.requestId,
      promptRpcId,
      durablePromptRpcId: durablePrompt?.source?.rpcId,
      streamId: sessionStream?.value?.streamId,
      selectorIdentity: SESSION_STREAM_SELECTOR_ID,
      candidateDecoyCount,
      selectedDecoyCount,
      decoyRejected: candidateDecoyCount === 1 && selectedDecoyCount === 0,
      promptObserved,
      deltas,
      usage,
      finish,
      assistantMessageCount,
    }
    await send('Page.reload', { ignoreCache: true }, sessionId)
    let history
    for (let attempt = 0; attempt < 800; attempt += 1) {
      const view = await send('Runtime.evaluate', {
        expression: `(() => {
          const row = document.querySelector(${JSON.stringify(`[data-row-key="session:${createdSessionId}"]`)})
          row?.querySelector('button')?.click()
          const root = document.querySelector(${JSON.stringify(`[data-conversation-session="${createdSessionId}"]`)})
          const text = root?.textContent ?? ''
          return {
            sessionId: row?.getAttribute('data-row-key')?.slice(8),
            prompt: text.includes(${JSON.stringify(promptText)}),
            reply: text.includes('T074 model reply'),
            replyCount: text.split('T074 model reply').length - 1,
          }
        })()`, returnByValue: true,
      }, sessionId)
      history = view.result.value
      if (history?.prompt && (verifyPromptReceipt || history?.reply)) break
      await delay(25)
    }
    if (!history?.prompt || (!verifyPromptReceipt && !history.reply)) {
      throw new Error('T074 stage history: persisted conversation did not render after reload')
    }
    sessionUi = {
      sessionId: createdSessionId,
      create: { status: createdRequest.status, body: createdBody },
      prompt: { status: promptRequest.status, body: promptBody, text: promptText },
      rendered,
      list: listed.result.value,
      stream,
      history,
    }
    }
    }
  }
  let settingsUi
  if (verifySettings) {
    const namespaces = remote.settingsRead?.body?.result?.value?.namespaces
    if (remote.settingsRead?.status !== 200 || !Array.isArray(namespaces)
      || !namespaces.some(namespace => namespace.ns === 'ui-theme')) {
      throw new Error('T071 stage settings-form: ui-theme namespace did not become ready')
    }
    await send('Runtime.evaluate', {
      expression: `(() => {
        const button = [...document.querySelectorAll('button')]
          .find(candidate => /^(continue|继续)$/i.test(candidate.textContent?.trim() ?? ''))
        button?.click()
        return button !== undefined
      })()`,
      returnByValue: true,
    }, sessionId)
    const openSettingsMenu = async () => {
      await send('Runtime.evaluate', {
        expression: `(() => {
          const trigger = document.querySelector('[aria-label="Open sidebar"]')
          trigger?.click()
          return trigger !== null
        })()`,
        returnByValue: true,
      }, sessionId)
      await send('Runtime.evaluate', {
        expression: `(() => {
          const trigger = document.querySelector('[aria-label="Account menu"]')
          trigger?.click()
          return trigger !== null
        })()`,
        returnByValue: true,
      }, sessionId)
    }
    await openSettingsMenu()
    for (let attempt = 0; attempt < 200; attempt += 1) {
      const ready = await send('Runtime.evaluate', {
        expression: `[...document.querySelectorAll('button,a,[role="button"]')].some(element =>
          /settings|设置/i.test((element.textContent ?? '') + ' ' + (element.getAttribute('aria-label') ?? '')))`,
        returnByValue: true,
      }, sessionId)
      if (ready.result.value) break
      await delay(25)
    }
    const clickSettings = () => send('Runtime.evaluate', {
      expression: `(() => {
        const target = [...document.querySelectorAll('button,a,[role="button"]')]
          .find(element => /^(settings|设置)$/i.test(element.textContent?.trim() ?? '')
            || /settings|设置/i.test(element.getAttribute('aria-label') ?? ''))
        target?.click()
        return target !== undefined
      })()`,
      returnByValue: true,
    }, sessionId)
    let opened = await clickSettings()
    let reopenRequested = false
    for (let attempt = 0; attempt < 200; attempt += 1) {
      const rendered = await send('Runtime.evaluate', {
        expression: `document.querySelector('[role="dialog"][data-shortcut-modal="settings"]')?.textContent ?? ''`,
        returnByValue: true,
      }, sessionId)
      if (rendered.result.value) {
        const correlated = await send('Runtime.evaluate', {
          expression: `(() => {
            const namespace = ${JSON.stringify(namespaces)}
              .find(candidate => candidate.ns === 'ui-theme')
            const dialog = document.querySelector('[role="dialog"][data-shortcut-modal="settings"]')
            const selected = dialog?.querySelector('button[aria-pressed="true"]')
            const choices = [...(dialog?.querySelectorAll('button[aria-pressed]') ?? [])]
              .map(button => ({ text: button.textContent?.trim() ?? '', pressed: button.getAttribute('aria-pressed') }))
            return {
              namespace,
              control: selected ? {
                text: selected.textContent?.trim() ?? '',
                pressed: selected.getAttribute('aria-pressed'),
                choices,
              } : null,
              dialogText: dialog?.textContent ?? '',
            }
          })()`,
          returnByValue: true,
        }, sessionId)
        const evidence = correlated.result.value
        // The dialog shell can render before its asynchronous controls mount.
        if (!evidence?.control) {
          await delay(25)
          continue
        }
        const preference = evidence.namespace?.value?.preference
        const selected = evidence.control?.text?.toLowerCase()
        const schema = evidence.namespace?.schema
        const preferenceSchema = schema?.refs?.[schema?.refs?.[schema?.uid]?.dict?.preference]
        if (preferenceSchema?.type !== 'union'
          || typeof evidence.namespace.revision !== 'number'
          || typeof preference !== 'string'
          || evidence.control?.pressed !== 'true'
          || evidence.control.choices.length < 3
          || !selected?.includes(preference.toLowerCase())) {
          throw new Error(`T071 stage settings-form: ui-theme schema/value/control did not correlate: ${JSON.stringify(evidence)}`)
        }
        settingsUi = {
          opened: opened.result.value,
          via: 'account-menu',
          text: rendered.result.value,
          evidence,
        }
        if (verifySettingsMutate) {
          const before = evidence.namespace
          const target = evidence.control.choices.find(choice => choice.pressed !== 'true')
          let clicked = false
          let menuOpened = false
          for (let attempt = 0; attempt < 200; attempt += 1) {
            const result = await send('Runtime.evaluate', {
              expression: `(() => {
                const dialog = document.querySelector('[role="dialog"][data-shortcut-modal="settings"]')
                if (!dialog) return 'closed'
                const button = [...dialog.querySelectorAll('button[aria-pressed="false"]')]
                  .find(candidate => candidate.textContent?.trim() === ${JSON.stringify(target?.text)})
                if (!button || button.disabled) return 'pending'
                button.click()
                return 'clicked'
              })()`, returnByValue: true,
            }, sessionId)
            if (result.result.value === 'clicked') {
              clicked = true
              break
            }
            if (result.result.value === 'closed') {
              if (!menuOpened) {
                await openSettingsMenu()
                menuOpened = true
              }
              if ((await clickSettings()).result.value) menuOpened = false
            }
            await delay(25)
          }
          if (!clicked) throw new Error('T072 alternate theme control was not clickable')
          const rpc = async (method, args) => {
            const result = await send('Runtime.evaluate', {
              expression: `(async () => {
                const response = await fetch('api/' + ${JSON.stringify(method)}, {
                  method: 'POST', headers: { 'content-type': 'application/json' },
                  body: JSON.stringify({ type: 'client-request', rpcId: crypto.randomUUID(), method: ${JSON.stringify(method)}, payload: { args: ${JSON.stringify(args)} } }),
                })
                return { status: response.status, body: await response.json() }
              })()`, awaitPromise: true, returnByValue: true,
            }, sessionId)
            return result.result.value
          }
          let current
          let renderedSelection
          let reopenRequested = false
          let reopened = false
          for (let attempt = 0; attempt < 200; attempt += 1) {
            const described = await rpc('settings/describe', {})
            current = described.body?.result?.value?.namespaces?.find(candidate => candidate.ns === 'ui-theme')
            if (current?.revision > before.revision && current?.value?.preference !== before.value.preference) {
              const rendered = await send('Runtime.evaluate', {
                expression: `(() => {
                  const dialog = document.querySelector('[role="dialog"][data-shortcut-modal="settings"]')
                  if (!dialog) return null
                  return [...dialog.querySelectorAll('button[aria-pressed]')]
                    .find(candidate => candidate.textContent?.trim() === ${JSON.stringify(target?.text)})
                    ?.getAttribute('aria-pressed')
                })()`, returnByValue: true,
              }, sessionId)
              renderedSelection = rendered.result.value
              if (renderedSelection === 'true') break
              // The Settings panel can close while the mutation is applied.
              if (renderedSelection === null && !reopened) {
                if (!reopenRequested) {
                  await openSettingsMenu()
                  reopenRequested = true
                }
                reopened = (await clickSettings()).result.value
              }
            }
            await delay(25)
          }
          if (renderedSelection !== 'true') {
            throw new Error('T072 stage settings-mutation: committed preference did not render')
          }
          const state = JSON.stringify({ value: current.value, user: current.user, revision: current.revision })
          const conflict = await rpc('settings/mutate', {
            ns: 'ui-theme', ops: [{ op: 'set', path: ['preference'], value: before.value.preference }],
            expectedRevision: before.revision,
          })
          const afterConflict = await rpc('settings/describe', {})
          const invalid = await rpc('settings/mutate', {
            ns: 'ui-theme', ops: [{ op: 'set', path: ['preference'], value: 't072-invalid-theme' }],
            expectedRevision: current.revision,
          })
          const afterInvalid = await rpc('settings/describe', {})
          const volatileBefore = afterInvalid.body.result.value.namespaces
            .find(candidate => candidate.ns === 'ui-settings-general')
          const volatileValue = 't072-volatile-restart'
          const volatileMutation = await rpc('settings/mutate', {
            ns: 'ui-settings-general',
            ops: [{ op: 'set', path: ['welcomeNoticeVersion'], value: volatileValue }],
            expectedRevision: volatileBefore.revision,
          })
          let volatileCurrent
          for (let attempt = 0; attempt < 200; attempt += 1) {
            const described = await rpc('settings/describe', {})
            volatileCurrent = described.body?.result?.value?.namespaces
              ?.find(candidate => candidate.ns === 'ui-settings-general')
            if (volatileCurrent?.revision > volatileBefore.revision
              && volatileCurrent?.value?.welcomeNoticeVersion === volatileValue) break
            await delay(25)
          }
          const identity = candidate => JSON.stringify({ value: candidate.value, user: candidate.user, revision: candidate.revision })
          settingsUi.mutation = {
            before, target, current, conflict, invalid,
            volatile: { before: volatileBefore, result: volatileMutation, current: volatileCurrent, value: volatileValue },
            renderedSelection,
            statePreservedAfterConflict: identity(afterConflict.body.result.value.namespaces.find(candidate => candidate.ns === 'ui-theme')) === state,
            statePreservedAfterInvalid: identity(afterInvalid.body.result.value.namespaces.find(candidate => candidate.ns === 'ui-theme')) === state,
          }
        }
        break
      } else {
        if (!reopenRequested) {
          await openSettingsMenu()
          reopenRequested = true
        }
        const reopened = await clickSettings()
        if (reopened.result.value) {
          opened = reopened
          reopenRequested = false
        }
      }
      await delay(25)
    }
    if (!settingsUi) {
      throw new Error('T071 stage settings-ui: official Settings controls did not become ready')
    }
  }
  let eventReconnect
  if (verifyEventReconnect) {
    const initialMux = [...record.sockets.values()].find(entry => entry.url.endsWith('/api/remote.mux') && entry.handshakeStatus === 101 && !entry.closed)
    if (!initialMux) throw new Error('T070 stage initial-generation: original mux is not open')
    const trigger = async (label) => {
      const result = await send('Runtime.evaluate', {
        expression: `(async () => {
          const response = await fetch('/t070/commands-change', { method: 'POST' })
          return { status: response.status, body: await response.text() }
        })()`,
        awaitPromise: true,
        returnByValue: true,
      }, sessionId)
      if (result.exceptionDetails !== undefined) {
        throw new Error(result.exceptionDetails.exception?.description ?? result.exceptionDetails.text)
      }
      if (result.result.value?.status !== 204) {
        throw new Error(`T070 stage ${label}: trigger returned ${JSON.stringify(result.result.value)}`)
      }
    }
    const eventFrom = (requestId, offset) => {
      for (const frame of record.frames.slice(offset)) {
        if (frame.direction !== 'received' || frame.requestId !== requestId) continue
        const value = frame.value?.value
        if (value?.type === 'emit' && value.event === 'commands/change') return value
      }
    }
    const waitForEvent = async (requestId, offset, label) => {
      for (let attempt = 0; attempt < 600; attempt += 1) {
        const event = eventFrom(requestId, offset)
        if (event !== undefined) return event
        await delay(25)
      }
      throw new Error(`T070 stage ${label}: commands/change did not reach the browser`)
    }
    const firstFrame = record.frames.length
    await trigger('pre-interruption-event')
    const before = await waitForEvent(initialMux.requestId, firstFrame, 'pre-interruption-event')

    const closePrototype = await send('Runtime.evaluate', {
      expression: 'WebSocket.prototype',
      objectGroup: 't070-interrupt',
    }, sessionId)
    const closeSockets = await send('Runtime.queryObjects', {
      prototypeObjectId: closePrototype.result.objectId,
      objectGroup: 't070-interrupt',
    }, sessionId)
    const interrupted = await send('Runtime.callFunctionOn', {
      objectId: closeSockets.objects.objectId,
      functionDeclaration: `function () {
        for (const socket of this) {
          if (socket.url.endsWith('/api/remote.mux') && socket.readyState === WebSocket.OPEN) {
            socket.close(4000, 'T070 induced carrier loss')
            return true
          }
        }
        return false
      }`,
      returnByValue: true,
    }, sessionId)
    await send('Runtime.releaseObjectGroup', { objectGroup: 't070-interrupt' }, sessionId)
    if (interrupted.result.value !== true) throw new Error('T070 stage interruption: no open original mux was closed')
    for (let attempt = 0; attempt < 600 && !closedSockets.has(initialMux.requestId); attempt += 1) await delay(25)
    if (!closedSockets.has(initialMux.requestId)) throw new Error('T070 stage interruption: original mux did not close')

    let replacement
    for (let attempt = 0; attempt < 800; attempt += 1) {
      replacement = [...record.sockets.values()].find(entry => entry.requestId !== initialMux.requestId
        && entry.url.endsWith('/api/remote.mux') && entry.handshakeStatus === 101 && !entry.closed)
      if (replacement !== undefined) break
      await delay(25)
    }
    if (replacement === undefined) throw new Error('T070 stage reconnect: original Connection did not open a replacement mux')
    const replacementFrame = record.frames.length
    await trigger('post-reconnect-event')
    const after = await waitForEvent(replacement.requestId, replacementFrame, 'post-reconnect-event')
    eventReconnect = {
      before,
      interrupted: true,
      generationCount: [...record.sockets.values()].filter(entry => entry.url.endsWith('/api/remote.mux') && entry.handshakeStatus === 101).length,
      initialRequestId: initialMux.requestId,
      replacementRequestId: replacement.requestId,
      after,
    }
  }
  const cookies = (await send('Network.getCookies', { urls: [cleanUrl.href] }, sessionId)).cookies
  const authCookie = cookies.find(cookie => cookie.httpOnly && cookie.path === '/' && cookie.sameSite === 'Strict')
  const mux = [...record.sockets.values()].findLast(entry => entry.url.endsWith('/api/remote.mux') && !entry.closed)
  if (!mux) throw new Error('official mux WebSocket was not created')
  const prototype = await send('Runtime.evaluate', {
    expression: 'WebSocket.prototype',
    objectGroup: 't068-close',
  }, sessionId)
  const sockets = await send('Runtime.queryObjects', {
    prototypeObjectId: prototype.result.objectId,
    objectGroup: 't068-close',
  }, sessionId)
  await send('Runtime.callFunctionOn', {
    objectId: sockets.objects.objectId,
    functionDeclaration: `function () {
      for (const socket of this) {
        if (socket.readyState === WebSocket.OPEN || socket.readyState === WebSocket.CONNECTING) socket.close(1000, 'page closing')
      }
    }`,
  }, sessionId)
  for (let attempt = 0; attempt < 500 && !closedSockets.has(mux.requestId); attempt += 1) await delay(10)
  if (!closedSockets.has(mux.requestId)) throw new Error('timed out waiting for Network.webSocketClosed while closing page')
  await send('Page.navigate', { url: 'about:blank' }, sessionId)
  let pageClosed = false
  for (let attempt = 0; attempt < 200 && !pageClosed; attempt += 1) {
    const location = await send('Runtime.evaluate', { expression: 'location.href', returnByValue: true }, sessionId)
    pageClosed = location.result.value === 'about:blank'
    if (!pageClosed) await delay(10)
  }
  if (!pageClosed) throw new Error('timed out waiting for the authenticated page to close')
  await send('Runtime.releaseObjectGroup', { objectGroup: 't068-close' }, sessionId)
  if ((await send('Target.closeTarget', { targetId })).success !== true) throw new Error('Chromium did not close the authenticated page target')
  if (verifySettings) {
    const devtoolsClosed = new Promise(resolve => {
      socket.addEventListener('close', resolve, { once: true })
      socket.addEventListener('error', resolve, { once: true })
    })
    await send('Browser.close').catch(() => {})
    await bounded(devtoolsClosed, 'DevTools WebSocket close')
  } else {
    socket.close()
  }
  const result = `${JSON.stringify({
    ...value,
    nodeVersion: process.version,
    anonymousStatus,
    anonymousRpc,
    loginRedirectObserved: record.documents.some(entry => entry.status === 303),
    cleanLocation: value?.cleanLocation === cleanUrl.href,
    authCookie: authCookie === undefined ? null : {
      httpOnly: authCookie.httpOnly,
      sameSite: authCookie.sameSite,
      path: authCookie.path,
      domain: authCookie.domain,
      secure: authCookie.secure,
    },
    muxHandshakeStatus: mux?.handshakeStatus,
    muxClosed: closedSockets.has(mux.requestId),
    pageClosed,
    remote,
    settingsRead: remote.settingsRead,
    settingsUi,
    sessionUi,
    workspaceUi,
    terminalUi,
    pluginUi,
    interactionUi,
    muxFrames: record.frames.filter(frame => frame.requestId === mux.requestId),
    requests: record.requests,
    ...eventReconnect === undefined ? {} : { eventReconnect },
    rpc: record.rpc,
  })}\n`
  if (verifySettings) {
    const resultFile = process.env.CORDIS_T071_RESULT_FILE
    if (!resultFile) throw new Error('Settings result path is missing')
    const pendingResult = `${resultFile}.pending-${process.pid}`
    await writeFile(pendingResult, result, { mode: 0o600 })
    await rename(pendingResult, resultFile)
  } else {
    await new Promise((resolve, reject) => process.stdout.write(result, error => error ? reject(error) : resolve()))
  }
} finally {
  await terminateOwnedBrowser()
}
process.exit(0)
