// Shared workflow derived from the pinned official built-CLI oracle.
import { strict as assert } from 'node:assert'
import { execFileSync, spawn } from 'node:child_process'
import { createServer } from 'node:http'
import { createConnection } from 'node:net'
import { mkdir, mkdtemp, readdir, readFile, writeFile } from 'node:fs/promises'
import { dirname, join, resolve } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'

const [fixtureArg, resultArg, backend, hostArg, ...hostArgs] = process.argv.slice(2)
assert.ok(fixtureArg && resultArg && (backend === 'official' || (['rust', 'bun', 'historical-probe'].includes(backend) && hostArg)),
  'usage: node t117-replay.mjs FIXTURE RESULT official|rust|bun|historical-probe [HOST]')
const fixture = resolve(fixtureArg)
const result = resolve(resultArg)
const git = (...args) => execFileSync('git', ['-C', fixture, ...args], {
  encoding: 'utf8', env: { ...process.env, GIT_OPTIONAL_LOCKS: '0' },
}).trim()
const revision = 'fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159'
assert.equal(git('rev-parse', 'HEAD'), revision)
assert.equal(git('status', '--porcelain'), '')
assert.equal(process.versions.node, '24.21.0')
const work = await mkdtemp(join(process.env.CORDIS_T117_REPLAY_STATE ?? dirname(result), 't117-replay.'))
const runtimeRoot = join(work, 'runtime')
await mkdir(runtimeRoot)
const fixtureText = 'cordis-dsh-pinned-read-fixture'
await writeFile(join(work, 'probe.txt'), fixtureText + '\n')
const captureTiming = process.env.CORDIS_T117_CAPTURE_TIMING === '1'
const businessModelCalls = []
let modelRequests = 0
let offeredRead = false
let receivedToolResult = false
const fragments = ['official ', 'stream ', 'complete']
async function serveModel(request, response) {
  const arrived = performance.now()
  let bytes = ''
  for await (const chunk of request) bytes += chunk
  const input = JSON.parse(bytes)
  const hasRead = input.tools?.some(tool => tool.name === 'read') === true
  const toolBlocks = input.messages.flatMap(({ content }) => Array.isArray(content) ? content : [])
    .filter(block => block.type === 'tool_result')
  const businessTurn = hasRead || toolBlocks.some(block => block.tool_use_id === 'official-read')
  let sample
  if (businessTurn) {
    modelRequests += 1
    if (captureTiming) {
      sample = { arrived, packageInventory: input.dsh_plugin_packages ?? null }
      businessModelCalls.push(sample)
    }
  }
  const toolTurn = businessTurn && modelRequests === 1
  if (toolTurn) offeredRead = hasRead
  else if (businessTurn) receivedToolResult = JSON.stringify(toolBlocks).includes(fixtureText)
  response.writeHead(200, { 'content-type': 'text/event-stream' })
  const send = event => response.write(`event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`)
  send({ type: 'message_start', message: {
    id: `official-probe-${modelRequests}`, model: input.model, usage: { input_tokens: 5, output_tokens: 0 },
  } })
  send({ type: 'content_block_start', index: 0, content_block: toolTurn
    ? { type: 'tool_use', id: 'official-read', name: 'read', input: { file_path: join(work, 'probe.txt') } }
    : { type: 'text', text: '' },
  })
  if (!toolTurn) for (const text of businessTurn ? fragments : ['Fixture session']) {
    send({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text } })
  }
  send({ type: 'content_block_stop', index: 0 })
  send({ type: 'message_delta', delta: { stop_reason: toolTurn ? 'tool_use' : 'end_turn' }, usage: { output_tokens: 4 } })
  send({ type: 'message_stop' })
  response.end()
  if (sample) sample.responded = performance.now()
}
const model = createServer((request, response) => {
  serveModel(request, response).catch(() => response.destroy())
})
await new Promise(resolve => model.listen(0, '127.0.0.1', resolve))
const modelBase = `http://127.0.0.1:${model.address().port}`
const flags = ['--expose-internals', join(fixture, 'apps/cli/lib/bin.js'), '--profile', 'web', '--host', '127.0.0.1', '--port', '0', '--no-open']

async function fetchHeaders(url, options) {
  const response = await fetch(url, options)
  await response.body?.cancel()
  return response
}

function listenerIsClosed(url) {
  return new Promise(resolve => {
    const socket = createConnection({
      host: url.hostname, port: Number(url.port), signal: AbortSignal.timeout(2000),
    })
    socket.once('connect', () => {
      socket.destroy()
      resolve(false)
    })
    socket.once('error', error => resolve(error.code === 'ECONNREFUSED'))
  })
}

let sessionId
let expectedLinkOpening
const observations = []
const rowReceipts = []
const startupPhases = new Set([
  'validate-profile-mount', 'initialize-profile', 'start-actor', 'prepare-composition',
  'provide-loader', 'provide-cmdline', 'activate-environment', 'load-managed-plan',
  'settle-composition', 'mount-profile', 'read-web-origin', 'create-launch-url',
  'await-bootstrap-include', 'capture-row-inventory',
  'start-runtime', 'provide-environment', 'await-web-services', 'verify-web-origin', 'ready',
])
async function runGeneration() {
  const observation = { generation: observations.length + 1, phase: 'launch', listenerClosed: null }
  observations.push(observation)
  const launchStarted = performance.now()
  const historical = backend === 'historical-probe'
  const rowReceipt = join(work, `rows-${observation.generation}.json`)
  const terminalReceipt = join(work, `terminal-${observation.generation}.json`)
  const child = spawn(backend === 'official' ? process.execPath : resolve(hostArg),
    backend === 'official' ? flags : hostArgs, {
    cwd: work,
    env: { PATH: process.env.PATH, HOME: work, TMPDIR: work, GIT_OPTIONAL_LOCKS: '0',
      ...(backend === 'rust' ? { CORDIS_T117_ROW_RECEIPT: rowReceipt } : {}),
      ...(backend === 'bun' ? {
        CORDIS_BUN_TERMINAL_RECEIPT: terminalReceipt,
        ...(process.env.CORDIS_BUN_EMBED_LIB_DIR
          ? { LD_LIBRARY_PATH: resolve(process.env.CORDIS_BUN_EMBED_LIB_DIR) } : {}),
      } : {}),
      ...(backend !== 'official' && process.env.CORDIS_DSH_PROFILE_MOUNT
        ? { CORDIS_DSH_PROFILE_MOUNT: resolve(process.env.CORDIS_DSH_PROFILE_MOUNT) } : {}),
      CORDIS_T067_DSH_ROOT: fixture, CORDIS_T067_RUNTIME_ROOT: runtimeRoot,
      CORDIS_T067_NODE: process.execPath, CORDIS_JS_NODE_EXECUTABLE: process.execPath,
      ...(process.env.CORDIS_T067_CHROMIUM ? { CORDIS_T067_CHROMIUM: process.env.CORDIS_T067_CHROMIUM } : {}),
      DSH_HOME: join(work, 'home'), DSH_TELEMETRY_DISABLED: '1', DEEPSEEK_API_KEY: 'loopback-fixture', DEEPSEEK_BASE_URL: modelBase },
    stdio: ['ignore', 'pipe', 'pipe'],
    detached: true,
  })
  const exited = new Promise((resolve, reject) => {
    child.once('error', reject)
    child.once('exit', (code, signal) => resolve({ code, signal }))
  })
  // Drain child output without retaining private launch credentials or raw logs.
  let stderrTail = ''
  child.stderr.setEncoding('utf8')
  child.stderr.on('data', chunk => {
    stderrTail = (stderrTail + chunk).slice(-8192)
    const phase = [...stderrTail.matchAll(/^DSH (?:Bun )?startup phase: ([a-z-]+)$/gm)].at(-1)?.[1]
    if (startupPhases.has(phase)) observation.hostStartupPhase = phase
    if (stderrTail.includes('node-addon-require-builtin unsupported')) {
      observation.launchDiagnostic = 'node-addon-require-builtin-unsupported'
    }
    const shutdownTags = [
      ['DSH shutdown failures:', 'cleanup-failed'],
      ['Core graph cleanup:', 'core-graph-cleanup'],
      ['foreign Context generation is stale', 'stale-foreign-context'],
      ['V8 actor is unavailable', 'actor-unavailable'],
    ].filter(([marker]) => chunk.includes(marker) || stderrTail.includes(marker)).map(([, tag]) => tag)
    if (shutdownTags.length) {
      observation.shutdownDiagnostics = [...new Set([...(observation.shutdownDiagnostics ?? []), ...shutdownTags])]
    }
    if (historical && /dsh_static_client_t067\.rs:1388:\d+/u.test(stderrTail)) {
      observation.detail = 'historical-client-graph-revision-assertion'
    }
  })
  exited.catch(() => {})
  let buffer = ''
  let launch
  child.stdout.on('data', chunk => {
    if (launch) return
    buffer = (buffer + chunk.toString()).slice(-8192)
    const marker = backend === 'rust'
      ? /^cordis dsh ready: (http:\/\/127\.0\.0\.1:\d+\/\?token=[A-Za-z0-9_-]+)\r?\n/mu
      : /^dsh web: (http:\/\/127\.0\.0\.1:\d+\/\?token=[A-Za-z0-9_-]+)\r?\n/mu
    launch = marker.exec(buffer)?.[1]
  })
  let anonymous
  let launchStatus
  let anonymousStatus
  let exchangeStatus
  let rpcFacts
  let rpcStarted
  try {
    const deadline = performance.now() + 45_000
    while (!launch) {
      if (historical && child.pid) {
        for (const name of await readdir(runtimeRoot)) {
          if (!name.startsWith(child.pid + '-')) continue
          const candidate = await readFile(join(runtimeRoot, name, 'authenticated-url'), 'utf8').catch(() => '')
          if (/^http:\/\/127\.0\.0\.1:\d+\/\?token=[A-Za-z0-9_-]+$/u.test(candidate)) launch = candidate
        }
        if (launch) break
      }
      if (performance.now() >= deadline || child.exitCode !== null || child.signalCode !== null) {
        throw Error(`${backend} exited or timed out before readiness`)
      }
      await delay(25)
    }
    observation.phase = 'web-authentication'
    anonymous = new URL('/', launch)
    anonymousStatus = (await fetchHeaders(anonymous, { signal: AbortSignal.timeout(5000) })).status
    const exchange = await fetchHeaders(launch, { redirect: 'manual', signal: AbortSignal.timeout(5000) })
    exchangeStatus = exchange.status
    Object.assign(observation, { anonymousStatus, exchangeStatus })
    assert.equal(exchangeStatus, 303)
    const cookie = exchange.headers.getSetCookie().map(value => value.split(';', 1)[0]).join('; ')
    assert.ok(cookie.length > 0, 'launch exchange issued no cookie')
    launchStatus = (await fetchHeaders(anonymous, { headers: { cookie }, signal: AbortSignal.timeout(5000) })).status
    assert.equal(anonymousStatus, 401)
    assert.equal(launchStatus, 200)
    async function rpc(method, args, expectedError) {
      observation.phase = method
      rpcStarted = performance.now()
      observation.rpcStage = 'response-headers'
      if (method === 'settings/update') observation.settingsUpdate = expectedError ? 'conflict' : 'write'
      const rpcId = `acceptance-${method}`
      const response = await fetch(new URL(`/api/${method}`, anonymous), {
        method: 'POST',
        headers: { 'content-type': 'application/json', cookie },
        body: JSON.stringify({ type: 'client-request', rpcId, method, payload: { args } }),
        signal: AbortSignal.timeout(5000),
      })
      assert.equal(response.status, 200, `${method} HTTP status`)
      observation.rpcStage = 'response-body'
      const envelope = await response.json()
      assert.ok(envelope?.type === 'server-response' && envelope.rpcId === rpcId,
        `${method} returned an uncorrelated response`)
      delete observation.rpcStage
      delete observation.settingsUpdate
      if (expectedError !== undefined) {
        assert.ok(envelope?.result?.ok === false && envelope.result.error?.code === expectedError,
          `${method} did not return the expected conflict`)
        return expectedError
      }
      assert.ok(envelope?.result?.ok === true, `${method} failed`)
      return envelope.result.value
    }
    observation.authenticatedWebMs = performance.now() - launchStarted
    const inventory = await rpc('pluginInventory/list', {})
    assert.ok(Array.isArray(inventory.entries) && inventory.entries.length > 0)
    const inventoryRows = inventory.entries.map(({ entryId, moduleName, enabled, fiberPhase }) =>
      ({ entryId, moduleName, enabled, fiberPhase }))
    await writeFile(`${result}.inventory-${observation.generation}.json`,
      JSON.stringify({ pid: child.pid, rows: inventoryRows }, null, 2) + '\n',
      { flag: 'wx', mode: 0o600 })
    const settings = await rpc('settings/describe', {})
    assert.ok(settings.namespaces.length > 0)
    const before = await rpc('session/list', { _request: {} })
    assert.ok(Array.isArray(before.items))
    const restarted = sessionId !== undefined
    const chat = settings.namespaces.find(({ ns }) => ns === 'ui-chat')
    assert.ok(chat && Number.isFinite(chat.revision), 'missing ui-chat namespace revision')
    let settingsConflict
    if (!restarted) {
      expectedLinkOpening = chat.value.linkOpening === 'sidebar' ? 'new-tab' : 'sidebar'
      const saved = await rpc('settings/update', {
        ns: chat.ns, patch: { linkOpening: expectedLinkOpening }, expectedRevision: chat.revision,
      })
      assert.equal(saved.value.linkOpening, expectedLinkOpening)
      assert.ok(Number.isFinite(saved.revision) && saved.revision > chat.revision,
        'Settings revision did not advance')
      settingsConflict = await rpc('settings/update', {
        ns: chat.ns, patch: { linkOpening: chat.value.linkOpening }, expectedRevision: chat.revision,
      }, 'settings/conflict')
      const afterWrite = await rpc('settings/describe', {})
      assert.equal(afterWrite.namespaces.find(({ ns }) => ns === chat.ns)?.value.linkOpening, expectedLinkOpening)
      const created = await rpc('session/create', { request: { cwd: work } })
      assert.ok(typeof created.sessionId === 'string' && created.sessionId.length > 0,
        'session/create omitted the session identity')
      sessionId = created.sessionId
    } else {
      assert.equal(chat.value.linkOpening, expectedLinkOpening)
    }
    const after = await rpc('session/list', { _request: {} })
    assert.ok(after.items.some(item => item.sessionId === sessionId), 'persisted session absent from list')
    const readHistory = () => rpc('session/events', {
      request: { address: { kind: 'session', sessionId }, maxMessages: 100 },
    })
    const beforeReplay = restarted ? await readHistory() : undefined
    const promptStarted = performance.now()
    const prompt = await rpc('session/prompt', {
      request: { requestId: 'official-pinned-turn', sessionId, mode: 'queue', content: [{ type: 'text', text: 'Read probe.txt' }] },
    })
    const accepted = performance.now()
    assert.equal(prompt.accepted, true)
    const historyDeadline = performance.now() + 15_000
    let history
    do {
      history = await readHistory()
      if (JSON.stringify(history.records).includes(fragments.join(''))) break
      if (performance.now() >= historyDeadline) throw Error(`streamed response missing from session history (model requests: ${modelRequests})`)
      await delay(50)
    } while (true)
    const observed = performance.now()
    assert.equal(modelRequests, 2)
    const timing = {
      authenticatedWebMs: observation.authenticatedWebMs,
      promptAdmissionMs: accepted - promptStarted,
    }
    if (captureTiming && !restarted) {
      const [first, second] = businessModelCalls
      const modelServiceMs = (first.responded - first.arrived) + (second.responded - second.arrived)
      Object.assign(timing, {
        firstModelArrivalMs: first.arrived - promptStarted,
        toolRoundTripMs: second.arrived - first.responded,
        finalModelToHistoryMs: observed - second.responded,
        modelServiceMs,
        modelPackageInventories: [first.packageInventory, second.packageInventory],
        nonModelThroughFinalModelMs: second.responded - promptStarted - modelServiceMs,
        observedTurnMs: observed - promptStarted,
        observedNonModelMs: observed - promptStarted - modelServiceMs,
        historyPollingIntervalMs: 50,
      })
    }
    if (captureTiming) observation.timing = timing
    assert.equal(offeredRead, true)
    const businessEventTypes = new Set(['user/message', 'assistant/message', 'tool/call', 'tool/result', 'request/header', 'turn/start', 'turn/end'])
    const businessRecords = page => page.records.filter(record => businessEventTypes.has(record.event?.type))
    if (beforeReplay) assert.deepEqual(businessRecords(history), businessRecords(beforeReplay), 'idempotent retry added durable business events')
    assert.equal(receivedToolResult, true)
    rpcFacts = {
      settingsNamespaces: settings.namespaces.map(({ ns }) => ns).sort(),
      listCountBefore: before.items.length,
      listCountAfter: after.items.length,
      restoredSession: restarted,
      settingsConflict,
      linkOpening: expectedLinkOpening,
      restoredSetting: restarted,
      modelRequests, offeredRead, receivedToolResult, streamedText: fragments.join(''),
      historyCursorBeforeReplay: beforeReplay?.cursor, historyCursor: history.cursor, idempotentReplay: restarted,
    }
  } catch (error) {
    observation.failureKind = error instanceof assert.AssertionError ? 'assertion' : 'operation'
    if (observation.rpcStage) observation.rpcElapsedMs = performance.now() - rpcStarted
    throw error
  } finally {
    function signalGroup(signal) {
      if (!child.pid) return
      try { process.kill(-child.pid, signal) } catch (error) {
        if (error.code !== 'ESRCH') throw error
      }
    }
    let timer
    try {
      if (child.exitCode === null && child.signalCode === null) child.kill('SIGTERM')
      // Foreground shutdown can consume its full 30-second cleanup budget.
      const deadline = new Promise(resolve => { timer = setTimeout(resolve, 35_000) })
      let stopped = await Promise.race([exited, deadline])
      if (!stopped) {
        observation.shutdownTimedOut = true
        signalGroup('SIGKILL')
        stopped = await exited
      }
      observation.exit = stopped
    } finally {
      clearTimeout(timer)
      try {
        if (anonymous && observation.exit?.code === 0 && observation.exit.signal === null) {
          observation.listenerClosed = await listenerIsClosed(anonymous)
        }
      } finally {
        signalGroup('SIGKILL')
      }
    }
  }
  observation.phase = 'shutdown'
  assert.deepEqual(observation.exit, { code: 0, signal: null })
  assert.equal(observation.listenerClosed, true)
  if (backend === 'rust') {
    observation.phase = 'runtime-row-receipt'
    const rows = JSON.parse(await readFile(rowReceipt, 'utf8'))
    assert.equal(rows.pid, child.pid)
    rowReceipts.push(rows)
  }
  if (backend === 'bun') {
    observation.phase = 'terminal-ledger'
    const receipt = JSON.parse(await readFile(terminalReceipt, 'utf8'))
    assert.equal(receipt.pid, child.pid)
    assert.equal(receipt.workerJoined, true)
    assert.deepEqual(receipt.coreProjectionLedger, Object.fromEntries([
      'generationProjections', 'serviceProjections', 'effectRegistrations',
      'effectDispatchCallbacks', 'effectDispatchReplies', 'effectCallbackFailures',
      'childHandles', 'childReactivationCallbacks', 'mixinRegistrations',
      'eventRegistrations',
    ].map(key => [key, 0])))
    await writeFile(result + `.terminal-${observation.generation}.json`,
      JSON.stringify(receipt, null, 2) + '\n', { flag: 'wx' })
  }
  observation.phase = 'complete'
  return { pid: child.pid, anonymousStatus, exchangeStatus, launchStatus, exitCode: 0, listenerClosed: true, rpcFacts }
}

try {
  const generations = [await runGeneration(), await runGeneration()]
  assert.notEqual(generations[0].pid, generations[1].pid)
  assert.deepEqual(generations[0].rpcFacts.settingsNamespaces, generations[1].rpcFacts.settingsNamespaces)
  assert.equal(git('status', '--porcelain'), '')
  assert.notEqual(backend, 'historical-probe', 'historical launch is diagnostic only')
  if (backend === 'rust') {
    await writeFile(result + '.rows.json', JSON.stringify({ backend, revision, generations: rowReceipts }, null, 2) + '\n', { flag: 'wx' })
  }
  if (captureTiming) {
    await writeFile(result + '.timing.json',
      JSON.stringify({ backend, generations: observations.map(({ timing }) => timing) }, null, 2) + '\n',
      { flag: 'wx' })
  }
  await writeFile(result, JSON.stringify({ revision, backend, node: process.versions.node, sameProfile: true, generations }, null, 2) + '\n', { flag: 'wx' })
  console.log(`PASS ${backend} Settings and Session RPC across shutdown and same-profile process restart`)

} catch {
  await writeFile(result + '.failure.json', JSON.stringify({ backend, observations, modelRequests }, null, 2) + '\n', { flag: 'wx' })
  console.error(`FAIL ${backend} replay (see failure receipt)`)
  process.exitCode = 1
} finally {
  await new Promise(resolve => model.close(resolve))
}
