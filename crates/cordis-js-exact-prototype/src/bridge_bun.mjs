import { JSCallback } from 'bun:ffi'
import { AsyncLocalStorage } from 'node:async_hooks'

const contexts = new AsyncLocalStorage()

class AsyncVariable {
  get() {
    return contexts.getStore()?.get(this)
  }

  enter(value) {
    const previous = contexts.getStore()
    const next = new Map(previous)
    next.set(this, value)
    contexts.enterWith(next)
    return previous
  }

  enterIfActive(value) {
    return contexts.getStore()?.size ? this.enter(value) : noRestore
  }
}

const noRestore = Symbol('no async context to restore')

const core = Object.freeze({
  AsyncVariable,
  getAsyncContext: () => contexts.getStore(),
  setAsyncContext(previous) {
    if (previous !== noRestore) contexts.enterWith(previous)
  },
})

// Install the same facade prerequisites as the Deno bootstrap, in the
// Worker that owns these ops and their JavaScript callbacks.
export async function loadCordisFacade(ops) {
  if (Object.hasOwn(globalThis, '__cordisOps') || Object.hasOwn(globalThis, '__cordisCore')) {
    throw new Error('Cordis bridge is already installed in this runtime')
  }
  Object.defineProperties(globalThis, {
    __cordisCore: { value: core },
    __cordisOps: { value: ops },
  })
  return import('./host.js')
}

// Decode native metadata only on the Worker that owns the Context lease.
export function fiberProjectionOps(readMetadata, releaseMetadata, validateGeneration, readState, decode) {
  const validId = id => Number.isInteger(id) && id > 0 && id <= 0x7fffffff
  function validate(handle) {
    const id = Number(handle)
    return validId(id) && validateGeneration(id) === 1
  }
  function projection(handle) {
    const id = Number(handle)
    if (!validId(id)) return undefined
    const pointer = readMetadata(id)
    if (!pointer) return undefined
    try {
      return decode(pointer)
    } finally {
      releaseMetadata(pointer)
    }
  }

  return {
    op_foreign_context_fiber_name(handle) {
      const current = projection(handle)
      if (!current) throw new TypeError('foreign Context generation is stale')
      return current.name
    },
    op_foreign_context_fiber_state: handle => {
      const id = Number(handle)
      return validId(id) ? readState(id) : 4
    },
    op_foreign_context_root_projection: handle => projection(handle)?.root ?? 0,
    op_foreign_context_fiber_uid: handle => projection(handle)?.uid ?? 0,
    op_foreign_context_projection_generation: handle => validate(handle) ? Number(handle) : 0,
    op_foreign_context_validate: validate,
  }
}

// Core owns publication and lookup. Only the owning Worker retains the values.
export function serviceProjectionOps(operation, rootService, encodeName) {
  let next = 0
  const values = new Map()

  function lookup(handle, name, strict) {
    return operation(Number(handle), encodeName(name), strict ? 1 : 0, 0)
  }

  function publish(handle, name, value, replace) {
    const previous = replace ? lookup(handle, name, false) : 0
    if (next === 0x7fffffff) throw new RangeError('Bun Service identities exhausted')
    const token = ++next
    const status = operation(Number(handle), encodeName(name), replace ? 3 : 2, token)
    if (status === 0) {
      if (previous > 0) values.delete(previous)
      values.set(token, { handle, value })
    }
    return status
  }

  return {
    ops: {
      op_foreign_root_service_get: (root, name) => values.get(rootService(root, encodeName(name)))?.value,
      op_context_service_has(handle, name, strict) {
        const token = lookup(handle, name, strict)
        return token > 0 && values.has(token) ? 1 : token < 0 ? -1 : 0
      },
      op_context_service_get: (handle, name, strict) => values.get(lookup(handle, name, strict))?.value,
      op_context_service_provide: (handle, name, value) => publish(handle, name, value, false),
      op_context_service_set: (handle, name, value) => publish(handle, name, value, true),
    },
    retireInactive(validate) {
      for (const [token, owner] of values) {
        if (!validate(owner.handle)) values.delete(token)
      }
    },
    get liveCount() { return values.size },
    retire(handle) {
      for (const [token, owner] of values) {
        if (owner.handle === handle) values.delete(token)
      }
    },
  }
}

export function effectProjectionOps(open, close, configure, settle, detach) {
  const effects = new Map()

  const wake = new JSCallback(async token => {
    try {
      const effect = effects.get(token)
      if (!effect?.dispose) throw new Error('Bun cleanup callback is missing')
      await effect.dispose()
      settle(token, 1)
    } catch (error) {
      const frames = String(error?.stack).split('\n').slice(1, 6)
        .map(line => line.match(/(?:packages\/[\w./-]+\/)?[\w.-]+\.(?:m?js|ts):\d+:\d+/)?.[0]).filter(Boolean)
      console.error('Bun effect callback failed', token, frames.join(' '))
      settle(token, 0)
    }
  }, { args: ['i32'], returns: 'void', threadsafe: true })
  if (configure(wake.ptr) !== 1) {
    wake.close()
    throw new Error('cannot bind Bun Effect dispatcher')
  }

  return {
    ops: {
      op_effect_open(handle) {
        const token = open(Number(handle))
        if (!token) throw new TypeError('foreign Context generation is stale')
        effects.set(token, { children: [], dispose: undefined })
        return token
      },
      op_effect_child_push(token, child) {
        const effect = effects.get(token)
        if (!effect) return false
        effect.children.push(child)
        return true
      },
      op_effect_child_has: token => !!effects.get(token)?.children.length,
      op_effect_child_take: token => effects.get(token)?.children.pop(),
      op_effect_callback_set(token, dispose) {
        const effect = effects.get(token)
        if (!effect || effect.dispose) return false
        effect.dispose = dispose
        return true
      },
      op_effect_disarm: token => close(token, 1) === 1,
      op_effect_finish(token) {
        close(token, 0)
        return effects.delete(token)
      },
      op_foreign_context_sync_failure: () => false,
    },
    get liveCount() { return effects.size },
    close() {
      detach()
      wake.close()
    },
  }
}

export function eventProjectionOps(register, candidate, isRegistered, remove, emit, encodeName, decode, release) {
  const listeners = new Map()
  let frame
  const invoke = new JSCallback(token => {
    const listener = listeners.get(token)
    if (!frame || !listener) return -1
    if (listener.once) {
      listeners.delete(token)
      remove(token)
    }
    try {
      Reflect.apply(listener.callback, frame.receiver, frame.args)
      return 0
    } catch (error) {
      frame.failure = { error }
      return -1
    }
  }, { args: ['i32'], returns: 'i32' })
  return {
    ops: {
      op_foreign_event_on(handle, event, callback, prepend, global, once) {
        const flags = Number(prepend) | (Number(global) << 1) | (Number(once) << 2)
        const token = register(Number(handle), encodeName(event), flags)
        if (!token) throw new TypeError('cannot register listener on Bun Context')
        listeners.set(token, { handle, callback, once })
        return token
      },
      op_foreign_event_candidate(handle, event, epoch, index) {
        const ptr = candidate(Number(handle), encodeName(event), epoch, index)
        if (!ptr) return undefined
        try {
          return decode(ptr)
        } finally {
          release(ptr)
        }
      },
      op_foreign_event_is_registered: (owner, event, token) =>
        isRegistered(Number(owner), encodeName(event), token) === 1,
      op_foreign_event_emit_sync(handle, event, selected, receiver, args) {
        const previous = frame
        frame = { receiver, args }
        try {
          const status = emit(Number(handle), encodeName(event), encodeName(JSON.stringify(selected)), invoke.ptr)
          if (frame.failure) throw frame.failure.error
          if (status !== 0) throw new Error('core event dispatch failed')
        } finally {
          frame = previous
        }
      },
      op_event_callback: token => listeners.get(token)?.callback,
      op_event_off(token) {
        listeners.delete(token)
        return remove(token) === 1
      },
    },
    retireInactive(validate) {
      for (const [token, owner] of listeners) {
        if (!validate(owner.handle)) {
          listeners.delete(token)
          remove(token)
        }
      }
    },
    close() {
      invoke.close()
    },
    get liveCount() { return listeners.size },
    retire(handle) {
      for (const [token, owner] of listeners) {
        if (owner.handle === handle) listeners.delete(token)
      }
    },
  }
}


export function childProjectionOps(start, wait, ready, restart, finish, dispose, detach, encode) {
  const admissions = new Map()
  const settlements = new Map()
  const disposals = new Map()
  const callback = claims => new JSCallback((id, status) => {
    const resolve = claims.get(id)
    claims.delete(id)
    resolve?.resolve(status)
  }, { args: ['i32', 'i32'], returns: 'void', threadsafe: true })
  function activationResult(status) {
    return status < 0 ? BigInt(-status) : status === 1 ? 'activated' : status === 3 ? 'disposed' : status === 4 ? 'pending' : 'failed'
  }
  const admission = callback(admissions)
  const settlement = callback(settlements)
  const disposal = callback(disposals)

  return {
    ops: {
      op_context_child_start_foreign(parent, identity, name, inject, loaderPlan, realms) {
        if (loaderPlan) {
          throw new Error('Bun child needs Loader admission')
        }
        return BigInt(start(Number(parent), identity, encode(JSON.stringify([name, inject, realms ?? {}]))))
      },
      async op_context_child_wait_activation(handle) {
        const id = Number(handle)
        const existing = admissions.get(id)
        if (existing) return activationResult(await existing.promise)
        const claim = Promise.withResolvers()
        admissions.set(id, claim)
        const status = wait(id, admission.ptr)
        if (status !== 0) admissions.delete(id)
        const final = status || await claim.promise
        return activationResult(final)
      },
      op_context_child_restart_direct: handle => restart(Number(handle)) === 1,
      op_context_child_finish: handle => finish(Number(handle), 1) === 1,
      op_context_child_fail_direct: handle => finish(Number(handle), 0) === 1,
      async op_context_child_dispose_direct(handle) {
        const id = Number(handle)
        const existing = disposals.get(id)
        if (existing) return (await existing.promise) === 1
        const claim = Promise.withResolvers()
        disposals.set(id, claim)
        if (!dispose(id, disposal.ptr)) {
          disposals.delete(id)
          return false
        }
        return (await claim.promise) === 1
      },
      op_context_child_ready(handle) {
        const id = Number(handle)
        const existing = settlements.get(id)
        if (existing) return existing.promise
        const claim = Promise.withResolvers()
        settlements.set(id, claim)
        if (!ready(id, settlement.ptr)) {
          settlements.delete(id)
          return 4
        }
        return claim.promise
      },
    },
    close() {
      detach()
      admission.close()
      settlement.close()
      disposal.close()
    },
  }
}
