import { CFunction, JSCallback } from 'bun:ffi'
import { Worker } from 'node:worker_threads'

export function installBunController(
  entry = new URL('./bun_worker_entry.mjs', import.meta.url),
  { deferStdout = false } = {},
) {
  let worker
  let runtimeId = 0
  let terminal
  let stopping
  let stopPromise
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
      if (worker || stopPromise) throw new Error('Bun Worker is already started')
      const data = JSON.parse(payload)
      runtimeId = data.runtimeId >>> 0
      const configure = new CFunction({ ptr: data.configureInterrupt, args: ['u32', 'ptr'], returns: 'i32' })
      detachInterrupt = new CFunction({ ptr: data.detachInterrupt, args: ['u32'], returns: 'void' })
      fenceWorker = new CFunction({ ptr: data.fenceWorker, args: ['u32'], returns: 'void' })
      interrupt = new JSCallback(() => {
        if (!worker || stopping) return
        fenceWorker(runtimeId)
        fail(new Error('Bun Worker interrupted'))
        stopping = worker.terminate()
        stopping.catch(() => {})
      }, { args: [], returns: 'void', threadsafe: true })
      if (!configure(runtimeId, interrupt.ptr)) {
        interrupt.close()
        interrupt = undefined
        throw new Error('Bun interrupt setup rejected')
      }
      try {
        worker = new Worker(entry, { workerData: data, stdout: deferStdout })
      } catch (error) {
        try {
          detachInterrupt(runtimeId)
        } finally {
          interrupt.close()
          interrupt = undefined
        }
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
    stopNativeCordisFacade() {
      if (!worker && !stopPromise) return Promise.resolve(0)
      if (stopPromise) return stopPromise
      const currentWorker = worker
      const currentRuntimeId = runtimeId
      const currentInterrupt = interrupt
      const currentDetach = detachInterrupt
      const currentFence = fenceWorker
      stopPromise = (async () => {
        try {
          return stopping ? 0 : await call('stop')
        } catch (error) {
          currentFence?.(currentRuntimeId)
          throw error
        } finally {
          try {
            currentDetach?.(currentRuntimeId)
          } finally {
            try {
              currentInterrupt?.close()
            } finally {
              try {
                await (stopping ?? currentWorker?.terminate())
              } finally {
                worker = undefined
                stopping = undefined
                interrupt = undefined
                detachInterrupt = undefined
                fenceWorker = undefined
                stopPromise = undefined
              }
            }
          }
        }
      })()
      return stopPromise
    },
  })

  return call
}
