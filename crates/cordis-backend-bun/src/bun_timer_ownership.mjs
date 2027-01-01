import { AsyncLocalStorage } from 'node:async_hooks'
import { createRequire, syncBuiltinESMExports } from 'node:module'

const requireBuiltin = createRequire(import.meta.url)
const promiseTimers = requireBuiltin('node:timers/promises')
const callbackTimers = requireBuiltin('node:timers')

const inertTimerHandle = Object.freeze({
  ref() { return this },
  unref() { return this },
  refresh() { return this },
  hasRef() { return false },
  close() { return this },
  [Symbol.dispose]() {},
  [Symbol.toPrimitive]() { return 0 },
})

// The owner scope follows Bun's asynchronous execution. Timer handles and
// scheduling remain native Bun operations, including ref(), unref() and refresh().
export function installTimerOwnership(validate) {
  const scope = new AsyncLocalStorage()
  const owners = new Map()
  const timers = new Map()
  const timeoutIds = new Map()
  const immediateIds = new Map()
  const nativeTimeout = globalThis.setTimeout
  const nativeInterval = globalThis.setInterval
  const clearTimeout = globalThis.clearTimeout
  const clearInterval = globalThis.clearInterval
  const nativeImmediate = globalThis.setImmediate
  const clearImmediate = globalThis.clearImmediate

  function live(owner) {
    return !owner.retired && validate(Number(owner.handle)) === 1
  }

  function remember(record) {
    const { handle, owner, ids, id } = record
    timers.set(handle, record)
    if (id !== undefined) ids.set(id, record)
    owner.timers.add(record)
  }

  function forget(record) {
    const { handle, owner, ids, id } = record
    timers.delete(handle)
    if (id !== undefined && ids.get(id) === record) ids.delete(id)
    owner.timers.delete(record)
  }

  function schedule(native, clear, repeat, ids) {
    return function (callback, ...args) {
      const owner = scope.getStore()
      if (!owner || typeof callback !== 'function') {
        return Reflect.apply(native, this, [callback, ...args])
      }
      if (!live(owner)) return inertTimerHandle
      const handle = Reflect.apply(native, this, [function (...values) {
        if (!repeat) forget(record)
        if (!live(owner)) {
          clear(handle)
          forget(record)
          return
        }
        return Reflect.apply(callback, this, values)
      }, ...args])
      const numeric = Number(handle)
      const id = Number.isFinite(numeric) ? numeric : undefined
      const record = { handle, owner, clear, ids, id }
      remember(record)
      const refresh = handle.refresh
      if (typeof refresh === 'function') {
        Object.defineProperty(handle, 'refresh', {
          configurable: true,
          writable: true,
          value() {
            if (this !== handle) return Reflect.apply(refresh, this, [])
            if (!live(owner)) return handle
            const result = Reflect.apply(refresh, handle, [])
            remember(record)
            return result
          },
        })
      }
      for (const key of ['close', Symbol.dispose]) {
        const close = handle[key]
        if (typeof close !== 'function') continue
        Object.defineProperty(handle, key, {
          configurable: true,
          writable: true,
          value(...args) {
            const result = Reflect.apply(close, this, args)
            if (this === handle) forget(record)
            return result
          },
        })
      }
      return handle
    }
  }

  function clear(native, ids) {
    return function (handle) {
      if (handle === inertTimerHandle) return undefined
      const result = Reflect.apply(native, this, [handle])
      const record = timers.get(handle) ??
        (typeof handle === 'number' || typeof handle === 'string' ? ids.get(Number(handle)) : undefined)
      if (record?.ids === ids) forget(record)
      return result
    }
  }

  function claimPromiseTimer(options) {
    const owner = scope.getStore()
    if (!owner || (options !== undefined && (options === null ||
        typeof options !== 'object' || Array.isArray(options)))) return
    const callerSignal = options?.signal
    if (callerSignal !== undefined && !(callerSignal instanceof AbortSignal)) return
    const controller = new AbortController()
    const signal = callerSignal === undefined
      ? controller.signal
      : AbortSignal.any([callerSignal, controller.signal])
    let started = false
    return {
      options: { ref: options?.ref, signal },
      start() {
        if (started) return
        started = true
        if (live(owner)) owner.promiseTimers.add(controller)
        else controller.abort(new Error('Cordis timer generation retired'))
      },
      release() { owner.promiseTimers.delete(controller) },
    }
  }

  function wrapPromiseTimer(native, optionsIndex) {
    return function (...args) {
      const claim = claimPromiseTimer(args[optionsIndex])
      if (!claim) return Reflect.apply(native, this, args)
      args[optionsIndex] = claim.options
      claim.start()
      try {
        return Reflect.apply(native, this, args).finally(claim.release)
      } catch (error) {
        claim.release()
        throw error
      }
    }
  }

  const nativePromiseInterval = promiseTimers.setInterval
  promiseTimers.setTimeout = wrapPromiseTimer(promiseTimers.setTimeout, 2)
  promiseTimers.setImmediate = wrapPromiseTimer(promiseTimers.setImmediate, 1)
  promiseTimers.scheduler.wait = wrapPromiseTimer(promiseTimers.scheduler.wait, 1)
  promiseTimers.scheduler.yield = wrapPromiseTimer(promiseTimers.scheduler.yield, 1)
  promiseTimers.setInterval = function (delay, value, options) {
    const claim = claimPromiseTimer(options)
    if (!claim) return nativePromiseInterval(delay, value, options)
    const iterator = nativePromiseInterval(delay, value, claim.options)
    const release = async (operation, args) => {
      try {
        const result = await Reflect.apply(operation, iterator, args)
        if (result.done) claim.release()
        return result
      } catch (error) {
        claim.release()
        throw error
      }
    }
    return {
      [Symbol.asyncIterator]() { return this },
      next(...args) {
        claim.start()
        return release(iterator.next, args)
      },
      async return(...args) {
        try {
          return iterator.return
            ? await Reflect.apply(iterator.return, iterator, args)
            : { done: true, value: args[0] }
        } finally {
          claim.release()
        }
      },
    }
  }

  globalThis.setTimeout = schedule(nativeTimeout, clearTimeout, false, timeoutIds)
  globalThis.setInterval = schedule(nativeInterval, clearInterval, true, timeoutIds)
  globalThis.clearTimeout = clear(clearTimeout, timeoutIds)
  globalThis.clearInterval = clear(clearInterval, timeoutIds)

  globalThis.setImmediate = schedule(nativeImmediate, clearImmediate, false, immediateIds)
  globalThis.clearImmediate = clear(clearImmediate, immediateIds)

  const promisify = Symbol.for('nodejs.util.promisify.custom')
  for (const [wrapped, native, optionsIndex] of [
    [globalThis.setTimeout, nativeTimeout, 2],
    [globalThis.setImmediate, nativeImmediate, 1],
  ]) {
    const custom = Object.getOwnPropertyDescriptor(native, promisify)
    if (custom && typeof custom.value === 'function') {
      Object.defineProperty(wrapped, promisify, {
        ...custom,
        value: wrapPromiseTimer(custom.value, optionsIndex),
      })
    } else if (custom) {
      Object.defineProperty(wrapped, promisify, custom)
    }
  }
  for (const name of ['setTimeout', 'clearTimeout', 'setInterval', 'clearInterval', 'setImmediate', 'clearImmediate']) {
    callbackTimers[name] = globalThis[name]
  }
  syncBuiltinESMExports()

  return Object.freeze({
    run(handle, callback) {
      if (typeof handle !== 'bigint') return callback()
      let owner = owners.get(handle)
      if (!owner) {
        owner = { handle, timers: new Set(), promiseTimers: new Set(), retired: false }
        owners.set(handle, owner)
      }
      return scope.run(owner, callback)
    },
    retire(handle) {
      const owner = owners.get(handle)
      if (!owner) return
      owner.retired = true
      owners.delete(handle)
      for (const controller of owner.promiseTimers) {
        controller.abort(new Error('Cordis timer generation retired'))
      }
      owner.promiseTimers.clear()
      for (const record of owner.timers) {
        record.clear(record.handle)
        forget(record)
      }
    },
    close() {
      for (const handle of [...owners.keys()]) this.retire(handle)
    },
    get liveCount() { return timers.size },
  })
}
