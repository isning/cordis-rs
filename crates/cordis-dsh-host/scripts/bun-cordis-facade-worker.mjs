import assert from 'node:assert/strict'
import { parentPort, workerData } from 'node:worker_threads'
import { join } from 'node:path'
import { setTimeout } from 'node:timers/promises'
import { loadCordisFacade } from '../src/bridge_bun.mjs'
import { registerCordisHostModules } from '../src/bun_host_modules.mjs'
import { startBunWorker } from '../src/bun_worker_runtime.mjs'

async function verifyFacade(projections = {}) {
  const callbacks = new Map()
  let loaded = 0
  const capture = name => callback => {
    assert.equal(typeof callback, 'function')
    assert.equal(callbacks.has(name), false)
    callbacks.set(name, callback)
  }
  const facade = await loadCordisFacade({
    ...projections,
    op_child_projection_resources() {},
    op_host_facade_loaded() { loaded++ },
    op_context_portable_provider_dispatcher_set: capture('provider'),
    op_context_portable_event_dispatcher_set: capture('event'),
    op_host_pending_child_retirement_set: capture('retirement'),
    op_host_context_factory_set: capture('context'),
  })
  assert.equal(loaded, 1)
  assert.deepEqual([...callbacks.keys()], ['provider', 'event', 'retirement', 'context'])
  assert.equal(typeof facade.Context, 'function')
  assert.equal(Object.hasOwn(globalThis, '__cordisCore'), false)
  assert.equal(Object.hasOwn(globalThis, '__cordisOps'), false)
  assert.equal(Object.hasOwn(globalThis, '__cordisTimerOwnership'), false)
  await assert.rejects(loadCordisFacade({}), /already installed/)

  const { core } = await import('cordis:internal-bridge')
  const { AsyncVariable, getAsyncContext, setAsyncContext } = core
  const outer = new AsyncVariable()
  const inner = new AsyncVariable()
  const inactive = inner.enterIfActive('ignored')
  assert.equal(inner.get(), undefined)
  setAsyncContext(inactive)

  function start(value) {
    const previous = outer.enter(value)
    try {
      return (async () => {
        await setTimeout(0)
        assert.equal(outer.get(), value)
        assert.equal(inner.get(), undefined)
        const snapshot = getAsyncContext()
        const outerContext = inner.enterIfActive(value + 1)
        assert.equal(outerContext, snapshot)
        const continuation = Promise.resolve().then(() => {
          assert.equal(inner.get(), value + 1)
          assert.equal(outer.get(), value)
        })
        setAsyncContext(outerContext)
        assert.equal(inner.get(), undefined)
        await continuation
        assert.equal(inner.get(), undefined)
      })()
    } catch (error) {
      console.error(error)
      throw error
    } finally {
      setAsyncContext(previous)
    }
  }

  const work = [start(1), start(3)]
  assert.equal(outer.get(), undefined)
  await Promise.all(work)
  assert.equal(outer.get(), undefined)
  registerCordisHostModules(facade)
  return { createContext: callbacks.get('context'), facade }
}

async function verifyOfficialModules(upstream, facade) {
  const loader = await import(join(upstream, 'vendor/loader/lib/index.js'))
  const webserver = await import(join(upstream, 'packages/host/webserver/lib/index.js'))
  assert.equal(loader.default, loader.Loader)
  assert.equal(webserver.default, webserver.WebServer)
  assert.equal((await import('@deepseek-ai/cordis')).Context, facade.Context)
  assert.equal((await import('cordis')).Service, facade.Service)
  assert.ok(webserver.WebServer.prototype instanceof facade.Service)
}

if (!workerData) {
  await verifyFacade()
  parentPort.postMessage(0)
} else {
  await startBunWorker(workerData, parentPort, async (action, { facade, live }) => {
    if (action === 'official-modules') {
      await verifyOfficialModules(workerData.upstream, facade)
      return 0
    }
    assert.equal(action, 'official-web-port')
    const web = [...live.values()].find(ctx => ctx.fiber.name === 'dsh-web/webserver')
    assert.ok(web)
    assert.equal(web.fiber.effectiveConfig.port, 0)
    assert.equal(web.fiber.effectiveConfig.compression, 'gzip')
    return web.get('webServer').port
  })
}
