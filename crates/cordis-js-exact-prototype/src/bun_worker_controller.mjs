import { CFunction, JSCallback } from 'bun:ffi'
import { Worker } from 'node:worker_threads'

export function installBunController(
  entry = new URL('./bun_worker_entry.mjs', import.meta.url),
  { deferStdout = false } = {},
) {
  let worker
  let terminal
  let stopping
  let interrupt
  let detachInterrupt
  let fenceWorker
  let stdoutPublished = false
  let nextRequest = 0
  const pending = new Map()

  function fail(error) {
    terminal = error
    for (const { reject } of pending.values()) reject(error)
    pending.clear()
  }

  function call(action, args) {
    if (!worker || terminal) return Promise.reject(terminal ?? new Error('Bun Worker unavailable'))
    const request = ++nextRequest
    return new Promise((resolve, reject) => {
      pending.set(request, { resolve, reject })
      try {
        worker.postMessage({ request, action, ...args })
      } catch (error) {
        pending.delete(request)
        reject(error)
      }
    })
  }

  Object.assign(globalThis, {
    async startNativeCordisFacade(_, payload) {
      if (worker) throw new Error('Bun Worker is already started')
      const data = JSON.parse(payload)
      const configure = new CFunction({ ptr: data.configureInterrupt, args: ['ptr'], returns: 'i32' })
      detachInterrupt = new CFunction({ ptr: data.detachInterrupt, args: [], returns: 'void' })
      fenceWorker = new CFunction({ ptr: data.fenceWorker, args: [], returns: 'void' })
      interrupt = new JSCallback(() => {
        if (!worker || stopping) return
        fenceWorker()
        fail(new Error('Bun Worker interrupted'))
        stopping = worker.terminate()
        stopping.catch(() => {})
      }, { args: [], returns: 'void', threadsafe: true })
      if (!configure(interrupt.ptr)) {
        interrupt.close()
        throw new Error('Bun interrupt setup rejected')
      }
      try {
        worker = new Worker(entry, { workerData: data, stdout: deferStdout })
      } catch (error) {
        detachInterrupt()
        interrupt.close()
        throw error
      }
      stdoutPublished = !deferStdout
      terminal = undefined
      worker.on('error', fail)
      worker.on('exit', code => fail(new Error(`Bun Worker exited: ${code}`)))
      worker.on('message', ({ request, error, value }) => {
        const claim = pending.get(request)
        if (!claim) return
        pending.delete(request)
        if (error) claim.reject(new Error(error))
        else claim.resolve(value)
      })
      return call('ready')
    },
    activateNativeCordisFacade: (id, payload) => call('activate', { id, package: JSON.parse(payload) }),
    retireNativeCordisFacade: id => call('retire', { id }),
    cordisResolveProfilePackages: (_, payload) => call('resolve-profile-packages', { package: JSON.parse(payload) }),
    cordisInspectPackages: (_, payload) => call('inspect-packages', { package: JSON.parse(payload) }),
    cordisSettleLoader: id => call('loader-settle', { id }),
    cordisDrainAgentLoop: () => call('agent-loop-drain'),
    cordisVerifyWebOrigin: () => call('verify-web-origin'),
    cordisPublishStdout() {
      if (!worker || terminal) return 1
      if (!stdoutPublished) {
        worker.stdout.pipe(process.stdout, { end: false })
        stdoutPublished = true
      }
      return 0
    },
    async stopNativeCordisFacade() {
      if (!worker) return 0
      try {
        return stopping ? 0 : await call('stop')
      } catch (error) {
        // A failed stop can leave native targets pointing into this Worker.
        fenceWorker()
        throw error
      } finally {
        // Detach the native wake before releasing its controller closure.
        detachInterrupt()
        interrupt.close()
        await (stopping ?? worker.terminate())
        worker = undefined
        stopping = undefined
      }
    },
  })

  return call
}
