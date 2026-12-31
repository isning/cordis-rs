import { core, primordials } from 'ext:core/mod.js'
import { op_timer_ownership_install, op_timer_owner_count } from 'ext:core/ops'
import { installTimerOwnership } from 'cordis:internal-bridge'

// Web timers keep Deno's native IDs, scheduling, nesting and async propagation.
const { converters } = core.loadExtScript('ext:deno_webidl/00_webidl.js')
const nodeTimers = core.loadExtScript('ext:deno_node/internal/timers.mjs')
const { Timeout, getActiveTimer, kDestroy, kTimerId } = nodeTimers
const createNodeTimer = Object.getOwnPropertySymbols(Timeout.prototype)
  .find(symbol => symbol.description === 'createTimer')
if (createNodeTimer === undefined) throw new Error('Deno Node Timeout scheduling method is missing')
const nativeCreateNodeTimer = Timeout.prototype[createNodeTimer]
const nativeDestroyNodeTimer = Timeout.prototype[kDestroy]
const nativeSuspendNodeTimer = nodeTimers.suspendTimeout
const { AggregateError, ArrayPrototypePush, ReflectApply, SafeSet, TypeError: TimerTypeError } = primordials
const nodeTimerIds = new SafeSet()
const scope = new core.AsyncVariable()
const host = { handles: new Set(), retired: false }
const owners = new Set()
const contexts = new WeakMap()
const instances = new Map()
const handles = new Map()
const nativeQueueMicrotask = globalThis.queueMicrotask
const nativeTimeout = globalThis.setTimeout
const nativeInterval = globalThis.setInterval
const nativeClearTimeout = globalThis.clearTimeout
const nativeClearInterval = globalThis.clearInterval

// All Node Timeout producers, including stream keep-alive timers and refresh(),
// enter this pinned Deno scheduling method. Keep Deno's timer and hook machinery.
Timeout.prototype[createNodeTimer] = function () {
  if (host.retired) throw new TimerTypeError('timer owner has been disposed')
  const id = ReflectApply(nativeCreateNodeTimer, this, [])
  const timer = this._timer
  const callback = timer._onTimeout
  timer._onTimeout = function (...args) {
    try {
      return ReflectApply(callback, this, args)
    } finally {
      if (getActiveTimer(id) === undefined) nodeTimerIds.delete(id)
    }
  }
  nodeTimerIds.add(id)
  return id
}

Timeout.prototype[kDestroy] = function () {
  const id = this[kTimerId]
  try {
    return ReflectApply(nativeDestroyNodeTimer, this, [])
  } finally {
    if (getActiveTimer(id) === undefined) nodeTimerIds.delete(id)
  }
}

nodeTimers.suspendTimeout = function (timeout) {
  nativeSuspendNodeTimer(timeout)
  if (timeout && getActiveTimer(timeout[kTimerId]) === undefined) {
    nodeTimerIds.delete(timeout[kTimerId])
  }
}

function forget(owner, handle, cancelled = false) {
  handles.delete(handle)
  owner.handles.delete(handle)
  if (owner.handles.size === 0) {
    owners.delete(owner)
  }
  op_timer_owner_count(owners.size, cancelled)
}

function assertTimerReceiver(receiver) {
  if (receiver != null && receiver !== globalThis) throw new TypeError('Illegal invocation')
}

const INERT_RETIRED_TIMER = Object.freeze({
  ref() { return this },
  unref() { return this },
  refresh() { return this },
  hasRef() { return false },
  close() { return this },
  [Symbol.dispose]() {},
  [Symbol.toPrimitive]() { return 0 },
})

function schedule(receiver, native, clear, repeat, callback, delay, args) {
  assertTimerReceiver(receiver)
  const owner = scope.get() ?? host
  if (host.retired) throw new TypeError('timer owner has been disposed')
  if (typeof callback !== 'function') throw new TypeError('callback must be a function')
  // Native I/O callbacks may already be in flight when their Fiber retires.
  // Any timer they request belongs to that retired owner and is cancelled.
  if (owner.retired) return INERT_RETIRED_TIMER
  const handle = native.call(globalThis, function (...firedArgs) {
    if (!repeat) forget(owner, handle)
    return Reflect.apply(callback, this, firedArgs)
  }, delay, ...args)
  owner.handles.add(handle)
  handles.set(handle, { owner, clear })
  owners.add(owner)
  op_timer_owner_count(owners.size, false)
  return handle
}

function clearTimer(receiver, native, handle) {
  assertTimerReceiver(receiver)
  const id = converters.long(handle)
  native.call(globalThis, id)
  const record = handles.get(id)
  if (record) forget(record.owner, id, true)
}

function retire(owner, errors) {
  owner.retired = true
  for (const handle of owner.handles) {
    try {
      handles.get(handle).clear.call(globalThis, handle)
    } catch (error) {
      ArrayPrototypePush(errors, error)
    } finally {
      // Deno clears the timer before invoking its synchronous destroy hooks.
      forget(owner, handle, true)
    }
  }
}

const timerOwnership = Object.freeze({
  run(context, callback) {
    const registry = typeof context === 'bigint' ? instances : contexts
    let owner = registry.get(context)
    if (!owner) {
      owner = { handles: new Set(), retired: false }
      registry.set(context, owner)
    }
    const previous = scope.enter(owner)
    try {
      return callback()
    } finally {
      core.setAsyncContext(previous)
    }
  },
  async activate(context, callback) {
    const failure = Promise.withResolvers()
    let owner
    try {
      const activation = this.run(context, () => {
        owner = scope.get()
        owner.microtaskFailure = failure
        return callback()
      })
      await Promise.race([
        activation,
        failure.promise.then(error => { throw error }),
      ])
    } finally {
      if (owner) owner.microtaskFailure = undefined
    }
  },
  retire(context) {
    const registry = typeof context === 'bigint' ? instances : contexts
    const owner = registry.get(context)
    if (!owner) return
    const errors = []
    retire(owner, errors)
    registry.delete(context)
    if (errors.length === 1) throw errors[0]
    if (errors.length > 1) {
      throw new AggregateError(errors, `Timer retirement failed for ${errors.length} timeout(s)`, {
        __proto__: null,
        cause: errors[0],
      })
    }
  },
})
installTimerOwnership(timerOwnership)

globalThis.queueMicrotask = function queueMicrotask(callback) {
  if (typeof callback !== 'function') throw new TypeError('callback must be a function')
  const owner = scope.get()
  if (!owner?.microtaskFailure) return nativeQueueMicrotask(callback)
  return nativeQueueMicrotask(() => {
    try {
      callback()
    } catch (error) {
      // Deliver an uncaught callback error to its active generation.
      if (!owner.microtaskFailure) throw error
      owner.microtaskFailure.resolve(error)
    }
  })
}

globalThis.setTimeout = function setTimeout(callback, delay = 0, ...args) {
  return schedule(this, nativeTimeout, nativeClearTimeout, false, callback, delay, args)
}
globalThis.setInterval = function setInterval(callback, delay = 0, ...args) {
  return schedule(this, nativeInterval, nativeClearInterval, true, callback, delay, args)
}
globalThis.clearTimeout = function clearTimeout(handle = 0) {
  clearTimer(this, nativeClearTimeout, handle)
}
globalThis.clearInterval = function clearInterval(handle = 0) {
  clearTimer(this, nativeClearInterval, handle)
}

op_timer_ownership_install(timerIds => {
  // Seal creation before running any destroy hooks. The global clear path can
  // also destroy a Node Timeout, so collect errors from both paths.
  const errors = []
  retire(host, errors)
  for (const owner of owners) retire(owner, errors)
  const pending = new SafeSet()
  for (const id of nodeTimerIds) pending.add(id)
  for (let index = 0; index < timerIds.length; index++) pending.add(timerIds[index])
  for (const id of pending) {
    const timer = getActiveTimer(id)
    if (!timer) continue
    try {
      ReflectApply(nativeDestroyNodeTimer, timer, [])
    } catch (error) {
      ArrayPrototypePush(errors, error)
    } finally {
      if (getActiveTimer(id) === undefined) nodeTimerIds.delete(id)
    }
  }
  if (errors.length) {
    throw new AggregateError(errors, `Timer retirement failed for ${errors.length} timeout(s)`, {
      __proto__: null,
      cause: errors[0],
    })
  }
}, () => {
  const ids = []
  for (const id of nodeTimerIds) {
    if (getActiveTimer(id) !== undefined) ArrayPrototypePush(ids, id)
  }
  return ids
}, instance => {
  timerOwnership.retire(instance)
})
