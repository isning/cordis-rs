import { plugin } from 'bun'
import { JSCallback } from 'bun:ffi'
import { AsyncLocalStorage } from 'node:async_hooks'
import { readFileSync } from 'node:fs'
import { dirname, resolve, sep } from 'node:path'
import { fileURLToPath } from 'node:url'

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

const hostJsUrl = new URL('./host.js', import.meta.url)
const hostJsPath = resolve(fileURLToPath(hostJsUrl))
const trustedSrcDir = dirname(hostJsPath) + sep
const trustedScriptsDir = resolve(dirname(hostJsPath), '..', 'scripts') + sep
const hostBridgePreamble =
  "import { core as __cordisBridgeCore, ops as __cordisBridgeOps, timerOwnership as __cordisBridgeTimerOwnership } from 'cordis:internal-bridge';\n"

let bridgeExports

function normalizeImporterPath(importer) {
  if (!importer) return ''
  if (importer.startsWith('file://')) {
    try {
      return resolve(fileURLToPath(importer))
    } catch {
      return ''
    }
  }
  return resolve(importer)
}

function isTrustedBridgeImporter(importer) {
  const resolved = normalizeImporterPath(importer)
  return resolved === hostJsPath ||
    resolved.startsWith(trustedSrcDir) ||
    resolved.startsWith(trustedScriptsDir)
}

// Install the private `Bun.plugin` internal bridge (`cordis:internal-bridge`)
// and inject the lexical bridge bindings into `host.js` in memory without
// modifying `src/host.js` on disk or exposing any `globalThis.__cordis*` globals.
export async function loadCordisFacade(ops, timerOwnership) {
  if (bridgeExports !== undefined) {
    throw new Error('Cordis bridge is already installed in this runtime')
  }
  bridgeExports = Object.freeze({ core, ops, timerOwnership })
  const injectedHostSource = hostBridgePreamble + readFileSync(hostJsPath, 'utf8')
  plugin({
    name: 'Cordis Private Internal Bridge',
    setup(builder) {
      builder.onResolve({ filter: /^cordis:internal-bridge$/ }, args => {
        if (!isTrustedBridgeImporter(args.importer)) {
          throw new Error('unauthorized cordis:internal-bridge import')
        }
        return { path: 'cordis:internal-bridge', namespace: 'cordis-internal-bridge' }
      })
      builder.onLoad({ filter: /.*/, namespace: 'cordis-internal-bridge' }, () => ({
        exports: bridgeExports,
        loader: 'object',
      }))
      builder.onLoad({ filter: /[/\\]host\.js$/ }, args => {
        if (resolve(args.path) !== hostJsPath) return undefined
        return { contents: injectedHostSource, loader: 'js' }
      })
    },
  })
  return import(hostJsUrl.href)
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
export function serviceProjectionOps(lookupService, provideService, setService, rootService, encodeName) {
  let next = 0
  const values = new Map()
  const byHandle = new Map()

  function addToken(handle, token, value) {
    values.set(token, { handle, value })
    let bucket = byHandle.get(handle)
    if (!bucket) {
      bucket = new Set()
      byHandle.set(handle, bucket)
    }
    bucket.add(token)
  }

  function removeToken(token) {
    const record = values.get(token)
    if (!record) return
    values.delete(token)
    const bucket = byHandle.get(record.handle)
    if (bucket) {
      bucket.delete(token)
      if (bucket.size === 0) byHandle.delete(record.handle)
    }
  }

  function lookup(handle, name, strict) {
    const packed = BigInt(lookupService(Number(handle), encodeName(name), strict ? 1 : 0))
    return {
      tag: Number((packed >> 32n) & 0xffn),
      token: Number(packed & 0xffffffffn),
    }
  }

  function publish(handle, name, value, replace) {
    const previous = replace ? lookup(handle, name, false) : undefined
    if (next === 0xffffffff) throw new RangeError('Bun Service identities exhausted')
    const token = (next + 1) >>> 0
    next = token
    const encoded = encodeName(name)
    const status = replace
      ? setService(Number(handle), encoded, token)
      : provideService(Number(handle), encoded, token)
    if (status === 0) {
      if (previous?.tag === 1 && previous.token > 0) removeToken(previous.token)
      addToken(handle, token, value)
    }
    return status
  }

  function retireBucket(handle, bucket) {
    byHandle.delete(handle)
    for (const token of bucket) values.delete(token)
  }

  return {
    ops: {
      op_foreign_root_service_get: (root, name) => values.get(rootService(root, encodeName(name)) >>> 0)?.value,
      op_context_service_has(handle, name, strict) {
        const { tag, token } = lookup(handle, name, strict)
        if (tag === 1) return token > 0 && values.has(token) ? 1 : -1
        return tag === 0 ? 0 : -1
      },
      op_context_service_get(handle, name, strict) {
        const { tag, token } = lookup(handle, name, strict)
        return tag === 1 ? values.get(token)?.value : undefined
      },
      op_context_service_provide: (handle, name, value) => publish(handle, name, value, false),
      op_context_service_set: (handle, name, value) => publish(handle, name, value, true),
    },
    retireInactive(validate) {
      for (const [handle, bucket] of [...byHandle.entries()]) {
        if (!validate(handle)) retireBucket(handle, bucket)
      }
    },
    get liveCount() { return values.size },
    retire(handle) {
      const bucket = byHandle.get(handle)
      if (bucket) retireBucket(handle, bucket)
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

const LISTENER_FLAG_GLOBAL = 1 << 0
const LISTENER_FLAG_PREPEND = 1 << 1
const LISTENER_FLAG_ONCE = 1 << 2

export function eventProjectionOps(register, candidate, isRegistered, remove, emit, encodeName, decode, release) {
  const listeners = new Map()
  const byHandle = new Map()
  let frame

  function addListener(token, handle, callback, once) {
    listeners.set(token, { handle, callback, once })
    let bucket = byHandle.get(handle)
    if (!bucket) {
      bucket = new Set()
      byHandle.set(handle, bucket)
    }
    bucket.add(token)
  }

  function removeListenerLocal(token) {
    const record = listeners.get(token)
    if (!record) return false
    listeners.delete(token)
    const bucket = byHandle.get(record.handle)
    if (bucket) {
      bucket.delete(token)
      if (bucket.size === 0) byHandle.delete(record.handle)
    }
    return true
  }

  const invoke = new JSCallback(token => {
    const listener = listeners.get(token)
    if (!frame || !listener) return -1
    if (listener.once) {
      removeListenerLocal(token)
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
        const flags =
          (global ? LISTENER_FLAG_GLOBAL : 0) |
          (prepend ? LISTENER_FLAG_PREPEND : 0) |
          (once ? LISTENER_FLAG_ONCE : 0)
        const token = register(Number(handle), encodeName(event), flags)
        if (!token) throw new TypeError('cannot register listener on Bun Context')
        addListener(token, handle, callback, once)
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
        removeListenerLocal(token)
        return remove(token) === 1
      },
    },
    retireInactive(validate) {
      for (const [handle, bucket] of [...byHandle.entries()]) {
        if (!validate(handle)) {
          byHandle.delete(handle)
          for (const token of bucket) {
            listeners.delete(token)
            remove(token)
          }
        }
      }
    },
    close() {
      invoke.close()
    },
    get liveCount() { return listeners.size },
    retire(handle) {
      const bucket = byHandle.get(handle)
      if (!bucket) return
      byHandle.delete(handle)
      for (const token of bucket) listeners.delete(token)
    },
  }
}

export function childProjectionOps(start, wait, ready, restart, finish, dispose, detach, encode) {
  const admissions = new Map()
  const settlements = new Map()
  const disposals = new Map()
  const admission = new JSCallback((id, tag, projectionId) => {
    const resolve = admissions.get(id)
    admissions.delete(id)
    resolve?.resolve({ tag: tag >>> 0, projectionId: BigInt(projectionId >>> 0) })
  }, { args: ['i32', 'u8', 'u32'], returns: 'void', threadsafe: true })
  const statusCallback = claims => new JSCallback((id, status) => {
    const resolve = claims.get(id)
    claims.delete(id)
    resolve?.resolve(status)
  }, { args: ['i32', 'i32'], returns: 'void', threadsafe: true })
  function activationResult({ tag, projectionId }) {
    if (tag === 5) return projectionId
    if (tag === 1) return 'activated'
    if (tag === 3) return 'disposed'
    if (tag === 4) return 'pending'
    return 'failed'
  }
  const settlement = statusCallback(settlements)
  const disposal = statusCallback(disposals)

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
        const packed = BigInt(wait(id, admission.ptr))
        const tag = Number((packed >> 32n) & 0xffn)
        const projectionId = packed & 0xffffffffn
        if (tag !== 0) {
          admissions.delete(id)
          return activationResult({ tag, projectionId })
        }
        return activationResult(await claim.promise)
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
