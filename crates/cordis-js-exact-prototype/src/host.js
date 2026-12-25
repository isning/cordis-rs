const ops = typeof __cordisBridgeOps !== 'undefined' ? __cordisBridgeOps : globalThis.__cordisOps
const core = typeof __cordisBridgeCore !== 'undefined' ? __cordisBridgeCore : globalThis.__cordisCore
const nodeHost = typeof globalThis.process?.versions?.node === 'string'
const timerOwnership = typeof __cordisBridgeOps !== 'undefined' ? __cordisBridgeTimerOwnership : globalThis.__cordisTimerOwnership

function runWithTimerOwner(owner, callback) {
  return timerOwnership ? timerOwnership.run(owner, callback) : callback()
}

function retireChildTimers(child) {
  timerOwnership?.retire(BigInt(child))
}
ops.op_host_facade_loaded()
const records = new WeakMap()
const contextTargets = new WeakMap()
const roots = new Map()
const registryIdentities = new WeakMap()
const registryRuntimes = new Map()
const registryViews = new WeakMap()
const registryRealms = new WeakMap()
let nextRegistryRealm = 0
const childFibers = new Map()
const fiberSettlements = new WeakMap()
const pendingChildViews = new WeakSet()
const busyFibers = new WeakSet()
const activationScope = new core.AsyncVariable()
const queuedFiberUpdates = new WeakMap()
const fiberConfigVersions = new WeakMap()
async function portableProviderDispatch() {
  const { invocation, instance, provider, request, owners, borrows, senders, receivers } =
    ops.op_context_portable_provider_take()
  const callback = ops.op_context_portable_provider_callback(provider)
  try {
    const claims = Object.freeze({
      owners: owners.map(({ handle, descriptor }) =>
        capabilityOwner(BigInt(instance), descriptor, handle)),
      borrows: borrows.map(capabilityReference),
      senders: senders.map(capabilitySender),
      receivers: receivers.map(capabilityReceiver),
    })
    const packet = await Reflect.apply(callback, undefined, [request, claims])
    ops.op_context_portable_provider_finish(BigInt(invocation), { status: 'ok', packet })
  } catch (error) {
    let code = 'portable/js-provider'
    let message = 'JavaScript portable provider threw an unprintable value'
    let receipt
    try {
      code = String(error?.code ?? 'portable/js-provider')
    } catch {}
    try {
      message = String(error?.diagnostic ?? error?.message ?? error)
    } catch {}
    try {
      receipt = error?.receipt
    } catch {}
    try {
      ops.op_context_portable_provider_finish(BigInt(invocation), {
        status: 'error',
        code,
        message,
        receipt,
      })
    } catch {
      ops.op_context_portable_provider_finish(BigInt(invocation), {
        status: 'error',
        code,
        message,
      })
    }
  }
}
ops.op_context_portable_provider_dispatcher_set(portableProviderDispatch)
function safeDiagnostic(error, fallback = 'JavaScript threw an unprintable value') {
  try {
    return String(error?.message ?? error)
  } catch {
    return fallback
  }
}
async function portableEventDispatch() {
  const { invocation, callback: callbackId, request, next } = ops.op_context_portable_event_take()
  const callback = ops.op_context_portable_event_callback(callbackId)
  const nextCall = next === undefined
    ? undefined
    : async packet => {
        const result = await ops.op_context_portable_event_next(next, packet)
        if (result.status === 'error') {
          const error = new PortableEventError(result.error)
          if (result.receipt !== undefined) error.nextReceipt = result.receipt
          throw error
        }
        return result.packet
      }
  try {
    const packet = await Reflect.apply(callback, undefined, [request, nextCall])
    ops.op_context_portable_event_finish(invocation, packet === undefined
      ? { status: 'miss' }
      : { status: 'ok', packet })
  } catch (error) {
    let outcome
    try {
      const nextReceipt = error instanceof PortableEventError ? error.nextReceipt : undefined
      if (Number.isInteger(nextReceipt) && nextReceipt >= 0 && nextReceipt <= 0xffffffff) {
        outcome = { status: 'next', receipt: nextReceipt }
      } else if (error?.name === 'PortableEventCodecError'
          || error?.kind === 'listenerDomain'
          || error instanceof PortableEventError) {
        outcome = {
          status: 'error',
          code: String(error?.code ?? `portable/${error.kind}`),
          message: String(error?.message ?? error),
        }
      } else {
        outcome = {
          status: 'panic',
          diagnostic: String(error?.stack ?? error?.message ?? error),
        }
      }
    } catch {
      outcome = {
        status: 'panic',
        diagnostic: 'JavaScript portable event listener threw an unprintable value',
      }
    }
    try {
      ops.op_context_portable_event_finish(invocation, outcome)
    } catch {
      ops.op_context_portable_event_finish(invocation, {
        status: 'panic',
        diagnostic: 'JavaScript portable event listener threw an unprintable value',
      })
    }
  }
}
ops.op_context_portable_event_dispatcher_set(portableEventDispatch)
// Correlation only: core's synchronous terminal claim decides first/repeat.
const fiberDisposals = new WeakMap()
const internal = Symbol('cordis-rs.context.internal')
const isSymbol = Symbol.for('cordis.is')
const accessorNames = new Set(['get', 'set', 'provide'])
const rootAccessors = new WeakMap()
const reflectedServices = new WeakMap()

function recordChildProjectionResources() {
  ops.op_child_projection_resources(registryRuntimes.size, childFibers.size, roots.size)
}

ops.op_host_pending_child_retirement_set(() => {
  const retired = ops.op_host_retired_children_take()
  for (const child of retired.children) {
    retireChildTimers(child)
    childFibers.delete(child)
  }
  for (const identity of retired.registryIdentities) registryRuntimes.delete(identity)
  if (ops.op_host_retire_terminal_projections()) {
    registryRuntimes.clear()
    childFibers.clear()
    roots.clear()
  }
  recordChildProjectionResources()
})

export const symbols = {
  shadow: Symbol.for('cordis.shadow'),
  caller: Symbol.for('cordis.caller'),
  receiver: Symbol.for('cordis.receiver'),
  original: Symbol.for('cordis.original'),
  decorator: Symbol.for('cordis.decorator'),
  initHooks: Symbol.for('cordis.initHooks'),
  checkProto: Symbol.for('cordis.checkProto'),
  root: Symbol.for('cordis.root'),
  effect: Symbol.for('cordis.effect'),
  filter: Symbol.for('cordis.filter'),
  isolate: Symbol.for('cordis.isolate'),
  intercept: Symbol.for('cordis.intercept'),
  init: Symbol.for('cordis.init'),
  check: Symbol.for('cordis.check'),
  invoke: Symbol.for('cordis.invoke'),
  metadata: Symbol.for('cordis.metadata'),
  extend: Symbol.for('cordis.extend'),
  tracker: Symbol.for('cordis.tracker'),
  mergeIntercept: Symbol.for('cordis.mergeIntercept'),
  resolveIntercept: Symbol.for('cordis.resolveIntercept'),
}

function rawRecord(value) {
  while (value && (typeof value === 'object' || typeof value === 'function')) {
    const record = records.get(value)
    if (record) {
      if (!record.parent) return record
      const parent = Object.getPrototypeOf(value)
      if (parent === record.parent) return record
      const owner = rawRecord(parent)
      if (!owner) return record
      Object.setPrototypeOf(record.isolate, parent[Context.isolate])
      Object.setPrototypeOf(record.intercept, parent[Context.intercept])
      return { ...owner, isolate: record.isolate, intercept: record.intercept }
    }
    value = Object.getPrototypeOf(value)
  }
}

const validationError = Symbol.for('ValidationError')

export class ValidationError extends TypeError {
  constructor(issues) {
    super(`invalid config:\n` + issues.map((issue) => {
      if (issue.path?.length) {
        return `  - ${issue.message} (at ${ValidationError.formatPath(issue.path)})`
      }
      return `  - ${issue.message}`
    }).join('\n'))
    this.issues = issues
  }

  issues
  name = 'ValidationError'

  static is(error) {
    return !!error?.[validationError]
  }

  static normalizePath(path = []) {
    return path.map((segment) => typeof segment === 'object' ? segment.key : segment)
  }

  static formatPath(path) {
    return ValidationError.normalizePath(path).map(String).join('.')
  }
}

Object.defineProperty(ValidationError.prototype, validationError, { value: true })

export function resolveConfig(runtime, config) {
  if (!runtime.Config) return config
  const result = runtime.Config['~standard'].validate(config)
  if ('then' in result) throw new TypeError('Async config validation is not supported')
  if (result.issues) throw new ValidationError(result.issues)
  return result.value
}

function resolveInject(inject, result = Object.create(null)) {
  if (!inject) return result
  if (Array.isArray(inject)) {
    for (const name of inject) result[name] = null
  } else if (Reflect.has(inject, symbols.checkProto)) {
    Object.assign(result, resolveInject(Object.getPrototypeOf(inject)))
    for (const name of Object.keys(inject)) result[name] = inject[name] ?? null
  } else {
    for (const name of Object.keys(inject)) result[name] = inject[name] ?? null
  }
  return result
}

export const c16 = [6, 2, 3, 4, 5, 1]
export const c256 = [20, 21, 26, 27, 32, 33, 38, 39, 40, 41, 42, 43, 44, 45, 56, 57, 62, 63, 68, 69, 74, 75, 76, 77, 78, 79, 80, 81, 92, 93, 98, 99, 112, 113, 129, 134, 135, 148, 149, 160, 161, 162, 163, 164, 165, 166, 167, 168, 169, 170, 171, 172, 173, 178, 179, 184, 185, 196, 197, 198, 199, 200, 201, 202, 203, 204, 205, 206, 207, 208, 209, 214, 215, 220, 221]

export const FiberState = { Pending: 0, Loading: 1, Active: 2, Failed: 3, Disposed: 4 }
export const LoggerLevel = { ERROR: 0, WARN: 1, INFO: 2, DEBUG: 3 }
export const defaultFormatters = {
  s: value => String(value),
  d: value => Math.trunc(Number(value)),
  i: value => Math.trunc(Number(value)),
  f: value => Number(value),
  o: value => JSON.stringify(value),
  O: value => JSON.stringify(value),
  c: () => '',
}

export function isBailed(value) {
  return value !== null && value !== false && value !== undefined
}

export function isObject(value) {
  return value && (typeof value === 'object' || typeof value === 'function')
}

export function getPropertyDescriptor(target, prop) {
  for (let proto = target; proto; proto = Object.getPrototypeOf(proto)) {
    const descriptor = Reflect.getOwnPropertyDescriptor(proto, prop)
    if (descriptor) return descriptor
  }
}

export function joinPrototype(first, second) {
  if (first === Object.prototype) return second
  const result = Object.create(joinPrototype(Object.getPrototypeOf(first), second))
  for (const key of Reflect.ownKeys(first)) {
    Object.defineProperty(result, key, Object.getOwnPropertyDescriptor(first, key))
  }
  return result
}

export function withProps(target, props) {
  if (!props) return target
  return new Proxy(target, {
    get: (inner, prop, receiver) => prop in props && prop !== 'constructor'
      ? Reflect.get(props, prop, receiver)
      : Reflect.get(inner, prop, receiver),
    set: (inner, prop, value, receiver) => prop in props && prop !== 'constructor'
      ? Reflect.set(props, prop, value, receiver)
      : Reflect.set(inner, prop, value, receiver),
  })
}

export class DisposableList {
  #sn = 0
  #head = new Map()
  #tail = new Map()
  #weak = new WeakMap()
  get length() { return this.#head.size + this.#tail.size }
  push(value) {
    const sn = ++this.#sn
    this.#tail.set(sn, value)
    this.#weak.set(value, sn)
    return () => this.#tail.delete(sn)
  }
  unshift(value) {
    const sn = -++this.#sn
    this.#head.set(sn, value)
    this.#weak.set(value, sn)
    return () => this.#head.delete(sn)
  }
  delete(value) {
    const sn = this.#weak.get(value)
    return !!sn && (sn < 0 ? this.#head : this.#tail).delete(sn)
  }
  clear() {
    const values = [...this]
    this.#head.clear()
    this.#tail.clear()
    return values
  }
  [Symbol.iterator]() {
    return [...this.#head.values()].reverse().concat([...this.#tail.values()]).values()
  }
  [Symbol.for('nodejs.util.inspect.custom')]() { return [...this] }
}

export function composeError(callback, getOuterStack = () => []) {
  try {
    return callback({ offset: 0, error: new Error() })
  } catch (error) {
    if (typeof error?.stack === 'string') {
      error.stack += `\n${getOuterStack().join('\n')}`
    }
    throw error
  }
}

export function buildOuterStack() { return () => [] }
export function getTraceable(_ctx, value) { return value }
export function createCallable(name, proto) {
  const callable = function (...args) { return callable[symbols.invoke]?.(...args) }
  Object.defineProperty(callable, 'name', { value: name, configurable: true })
  return Object.setPrototypeOf(callable, proto)
}

export class CordisError extends Error {
  static Code = { INACTIVE_EFFECT: 'INACTIVE_EFFECT' }
  constructor(code, message) {
    super(message)
    this.code = code
    this.name = 'Error'
  }
}

export class Service {
  static init = symbols.init
  static check = symbols.check
  static invoke = symbols.invoke
  static metadata = symbols.metadata
  static extend = symbols.extend
  static tracker = symbols.tracker
  static mergeIntercept = symbols.mergeIntercept
  static resolveIntercept = symbols.resolveIntercept
  constructor(ctx, name) {
    let self = this
    if (typeof this[symbols.invoke] === 'function') {
      const instance = this
      self = function (...args) { return instance[symbols.invoke](...args) }
      Object.setPrototypeOf(self, instance)
      Object.defineProperty(self, 'name', { value: name, writable: true, configurable: true })
    }
    self.ctx = ctx
    self.name = name
    Object.defineProperty(self, symbols.tracker, { value: { property: 'ctx' } })
    ctx.provide(name, self)
    return self
  }
  [symbols.extend](props) { return Object.assign(Object.create(this), props) }
  [symbols.filter]() { return true }
  [symbols.mergeIntercept](...values) { return Object.assign({}, ...values) }
  [symbols.resolveIntercept]() { return {} }
  static [Symbol.hasInstance](instance) {
    for (let value = instance; value; value = Object.getPrototypeOf(value)) {
      if (value.constructor === this) return true
    }
    return false
  }
}

export class Logger {
  static color(exporter, code, value) { return exporter.colors ? `\u001b[3${code}m${value}\u001b[0m` : String(value) }
  static code(name, level) {
    let hash = 0
    for (let index = 0; index < name.length; index++) hash = ((hash << 3) - hash) + name.charCodeAt(index) + 13 | 0
    const colors = !level ? [] : level >= 2 ? c256 : c16
    return colors[Math.abs(hash) % colors.length]
  }
  static format(exporter, message) {
    const args = [...message.args]
    if (typeof args[0] !== 'string') args.unshift('%o')
    let format = args.shift()
    format = format.replace(/%([a-zA-Z%])/g, (match, char) => {
      if (match === '%%') return '%'
      const formatter = exporter.formatters?.[char] ?? defaultFormatters[char]
      return typeof formatter === 'function' ? formatter(args.shift(), exporter, message) : match
    })
    return format + args.map(value => ` ${typeof value === 'object' ? JSON.stringify(value) : value}`).join('')
  }
  constructor(options, service) {
    Object.assign(this, options)
    for (const [type, level] of [['error', 0], ['warn', 1], ['info', 2], ['debug', 3]]) {
      this[type] = (...args) => service.emit(this.name, type, level, args)
    }
  }
  _method() {}
}

export class LoggerService {
  constructor() {
    const state = { exporters: new Map(), serial: 0 }
    const callable = name => new Logger({ name: name ?? 'root' }, callable)
    Object.setPrototypeOf(callable, LoggerService.prototype)
    callable.exporters = state.exporters
    callable.buffer = []
    callable.bufferSize = 1000
    callable.exporter = exporter => {
      const id = ++state.serial
      state.exporters.set(id, exporter)
      return async () => state.exporters.delete(id)
    }
    callable.emit = (name, type, level, args) => {
      const message = { sn: ++state.serial, ts: Date.now(), name, type, level, args }
      for (const exporter of state.exporters.values()) exporter.export(message)
    }
    return callable
  }
  [symbols.invoke]() {}
  error(...args) { return this().error(...args) }
  warn(...args) { return this().warn(...args) }
  info(...args) { return this().info(...args) }
  debug(...args) { return this().debug(...args) }
  exporter() {}
}

export function Inject(name, config) {
  return function (value, decorator) {
    if (decorator.kind === 'class') {
      if (!Object.hasOwn(value, 'inject')) {
        Object.defineProperty(value, 'inject', {
          writable: true,
          value: Object.create(Object.getPrototypeOf(value).inject ?? null),
        })
        Object.defineProperty(value.inject, symbols.checkProto, {
          writable: true,
          value: true,
        })
      }
      value.inject[name] = config
    } else if (decorator.kind === 'method') {
      const inject = (value[symbols.decorator] ??= {}).inject ??= Object.create(null)
      inject[name] = config
      decorator.addInitializer(function () {
        const property = this[symbols.tracker]?.property
        const hooks = this[symbols.initHooks] ??= []
        hooks.push(() => {
          this.ctx.inject(inject, (ctx) => {
            return value.call(property ? withProps(this, { [property]: ctx }) : this)
          })
        })
      })
    } else {
      throw new Error('@Inject() can only be used on class or class methods')
    }
  }
}
Inject.resolve = resolveInject

export class Fiber {
  _checkImpl() {}; _execute() {}; _getState() {}; _refresh() {}; _reload() {}; _replace() {}
  _resolve() {}; _setEpoch() {}; _unload() {}; _updateState() {}; assertActive() {}; await() {}
  effect() {}; getEffects() {}; get name() { return '' }; restart() {}; update() {}
}
export class RegistryService {
  _create() {}; _forward() {}; _unregister() {}; get counter() { return 0 }; entries() {}
  forEach() {}; get() {}; has() {}; inject() {}; keys() {}; plugin() {}; replace() {}
  resolve() {}; get size() { return 0 }; use() {}; values() {}
}
export class EventsService {
  _resolve() {}; bail() {}; dispatch() {}; emit() {}; on() {}; once() {}; parallel() {}
  register() {}; serial() {}; unregister() {}; waterfall() {}
}

function recordOf(value) {
  const record = rawRecord(value)
  if (!record) throw new TypeError('invalid Cordis Context receiver')
  if (record.foreign !== undefined && !ops.op_foreign_context_validate(record.foreign)) {
    throw new TypeError('foreign Context generation is stale')
  }
  return record
}

export class PortableServiceError extends Error {
  constructor(error) {
    super(error.message)
    this.name = 'PortableServiceError'
    this.kind = error.kind
    if (error.service !== undefined) this.service = error.service
    if (error.code !== undefined) this.code = error.code
    if (error.diagnostic !== undefined) this.diagnostic = error.diagnostic
    if (error.receipt !== undefined) this.receipt = error.receipt
  }
}

function portableResult(result) {
  if (result.status === 'error') {
    const error = new PortableServiceError(result.error)
    if (result.receipt !== undefined) error.receipt = result.receipt
    throw error
  }
  return result
}

// Generated portable bindings resolve through this explicit lane exactly
// once and retain the Core-issued occurrence handle. It does not infer from
// ordinary JavaScript Service values or change their identity semantics.
export function resolvePortable(ctx, descriptor) {
  const record = recordOf(ctx)
  if (record.foreign === undefined) {
    throw new TypeError('portable bindings require a plugin generation Context')
  }
  const { reference } = portableResult(
    ops.op_context_portable_resolve(record.foreign, descriptor),
  )
  return Object.freeze({
    invoke: async packet => {
      const result = await ops.op_context_portable_invoke(reference, packet)
      // Retire the host op while leaving the abandoned guest await suspended.
      if (result.status === 'cancelled') return new Promise(() => {})
      return portableResult(result).packet
    },
    invokeCall: async (packet, claims = {}) => {
      const owners = claims.owners ?? []
      const borrows = claims.borrows ?? []
      const senders = claims.senders ?? []
      const receivers = claims.receivers ?? []
      for (const values of [owners, borrows, senders, receivers]) {
        if (!Array.isArray(values)) throw new TypeError('portable call claims must be arrays')
      }
      const stage = values => values.map(value => {
        const operation = value?.[capabilityStage]
        if (typeof operation !== 'function') {
          throw new TypeError('portable call claim was not produced by a generated adapter')
        }
        return operation()
      })
      const result = await ops.op_context_portable_invoke_call(
        reference,
        packet,
        stage(owners),
        stage(borrows),
        stage(senders),
        stage(receivers),
      )
      if (result.status === 'error') {
        if (result.committed) {
          for (const value of [...owners, ...senders, ...receivers]) {
            value[capabilityCommit]()
          }
        }
        const error = new PortableServiceError(result.error)
        if (result.receipt !== undefined) error.receipt = result.receipt
        throw error
      }
      for (const value of [...owners, ...senders, ...receivers]) {
        value[capabilityCommit]()
      }
      return result.packet
    },
  })
}

// Generated providers publish one explicit portable callback through Core.
// The callback remains an actor-owned adapter; it does not become an ordinary
// JavaScript Service value or a second availability registry.
export function providePortable(ctx, descriptor, callback) {
  const record = recordOf(ctx)
  if (record.foreign === undefined) {
    throw new TypeError('portable bindings require a plugin generation Context')
  }
  if (typeof callback !== 'function') {
    throw new TypeError('portable provider callback must be a function')
  }
  portableResult(ops.op_context_portable_provide(record.foreign, descriptor, callback))
}

export class PortableCapabilityError extends Error {
  constructor(error) {
    super(error.message)
    this.name = 'PortableCapabilityError'
    this.kind = error.kind
    if (error.code !== undefined) this.code = error.code
    if (error.diagnostic !== undefined) this.diagnostic = error.diagnostic
  }
}

function capabilityResult(result) {
  if (result.status === 'error') {
    const error = new PortableCapabilityError(result.error)
    if (result.receipt !== undefined) error.receipt = result.receipt
    throw error
  }
  return result
}

const capabilityStage = Symbol('cordis.portable.capability.stage')
const capabilityCommit = Symbol('cordis.portable.capability.commit')

function capabilityOwner(instance, descriptor, handle) {
  let live = handle
  return Object.freeze({
    move: packet => {
      if (live === 0) throw new TypeError('portable capability owner was moved')
      const next = capabilityResult(ops.op_context_portable_capability_move(
        BigInt(instance), live, descriptor, packet,
      )).handle
      live = 0
      return capabilityOwner(instance, descriptor, next)
    },
    borrow: ctx => {
      if (live === 0) throw new TypeError('portable capability owner was moved')
      const record = recordOf(ctx)
      if (record.foreign === undefined || record.foreign !== BigInt(instance)) {
        throw new TypeError('portable capability borrow requires its owning generation Context')
      }
      const reference = capabilityResult(
        ops.op_context_portable_capability_borrow(record.foreign, live),
      ).handle
      return capabilityReference(reference)
    },
    release: async () => {
      if (live === 0) throw new TypeError('portable capability owner was moved')
      const releasing = live
      live = 0
      capabilityResult(await ops.op_context_portable_capability_release(releasing))
    },
    [capabilityStage]: () => {
      if (live === 0) throw new TypeError('portable capability owner was moved')
      return live
    },
    [capabilityCommit]: () => { live = 0 },
  })
}

function capabilityReference(reference) {
  let live = reference
  return Object.freeze({
    invoke: async packet => {
      if (live === 0) throw new TypeError('portable capability reference was closed')
      return capabilityResult(
        await ops.op_context_portable_capability_invoke(live, packet),
      ).packet
    },
    openStream: initialCredit => {
      if (live === 0) throw new TypeError('portable capability reference was closed')
      const stream = capabilityResult(
        ops.op_context_portable_capability_open_stream(live, initialCredit),
      )
      let open = true
      return Object.freeze({
        send: async packet => {
          if (!open) throw new TypeError('portable capability stream was closed')
          return capabilityResult(
            await ops.op_context_portable_capability_send(stream.sender, packet),
          )
        },
        grant: amount => {
          if (!open) throw new TypeError('portable capability stream was closed')
          return capabilityResult(
            ops.op_context_portable_capability_grant(stream.receiver, amount),
          )
        },
        recv: async () => {
          if (!open) throw new TypeError('portable capability stream was closed')
          const result = await ops.op_context_portable_capability_recv(stream.receiver)
          if (result.status === 'error') throw new PortableCapabilityError(result.error)
          return result.status === 'closed' ? undefined : result.packet
        },
        close: async () => {
          if (!open) throw new TypeError('portable capability stream was closed')
          open = false
          return capabilityResult(await ops.op_context_portable_capability_close_stream(
            stream.sender, stream.receiver,
          ))
        },
        split: () => {
          if (!open) throw new TypeError('portable capability stream was closed')
          open = false
          return Object.freeze({
            sender: capabilitySender(stream.sender),
            receiver: capabilityReceiver(stream.receiver),
          })
        },
      })
    },
    close: () => {
      if (live === 0) throw new TypeError('portable capability reference was closed')
      ops.op_context_portable_capability_drop_ref(live)
      live = 0
    },
    [capabilityStage]: () => {
      if (live === 0) throw new TypeError('portable capability reference was closed')
      return live
    },
  })
}

function capabilitySender(sender) {
  let live = sender
  return Object.freeze({
    send: async packet => {
      if (live === 0) throw new TypeError('portable capability sender was moved')
      return capabilityResult(await ops.op_context_portable_capability_send(live, packet))
    },
    [capabilityStage]: () => {
      if (live === 0) throw new TypeError('portable capability sender was moved')
      return live
    },
    [capabilityCommit]: () => { live = 0 },
  })
}

function capabilityReceiver(receiver) {
  let live = receiver
  return Object.freeze({
    grant: amount => {
      if (live === 0) throw new TypeError('portable capability receiver was moved')
      return capabilityResult(ops.op_context_portable_capability_grant(live, amount))
    },
    recv: async () => {
      if (live === 0) throw new TypeError('portable capability receiver was moved')
      const result = await ops.op_context_portable_capability_recv(live)
      if (result.status === 'error') throw new PortableCapabilityError(result.error)
      return result.status === 'closed' ? undefined : result.packet
    },
    close: async () => {
      if (live === 0) throw new TypeError('portable capability receiver was moved')
      const closing = live
      live = 0
      return capabilityResult(await ops.op_context_portable_capability_close_receiver(closing))
    },
    [capabilityStage]: () => {
      if (live === 0) throw new TypeError('portable capability receiver was moved')
      return live
    },
    [capabilityCommit]: () => { live = 0 },
  })
}

// Generated capability adapters call this explicit lane. The returned values
// are actor-local opaque representations; Core remains the occurrence and
// lifecycle authority.
export function issuePortableCapability(ctx, descriptor, callback) {
  const record = recordOf(ctx)
  if (record.foreign === undefined) {
    throw new TypeError('portable capability bindings require a plugin generation Context')
  }
  if (typeof callback !== 'function') {
    throw new TypeError('portable capability provider callback must be a function')
  }
  const { handle } = capabilityResult(
    ops.op_context_portable_capability_issue(record.foreign, descriptor, callback),
  )
  return capabilityOwner(record.foreign, descriptor, handle)
}

export class PortableEventError extends Error {
  constructor(error) {
    super(error.message)
    this.name = 'PortableEventError'
    this.kind = error.kind
    if (error.code !== undefined) this.code = error.code
    if (error.diagnostic !== undefined) this.diagnostic = error.diagnostic
    if (error.receipt !== undefined) this.receipt = error.receipt
  }
}

function portableEventFailure(record, error) {
  if (error.receipt !== undefined
      && !ops.op_context_portable_event_consume_failure_receipt(record.foreign, error.receipt)) {
    throw new TypeError('portable Event failure receipt is stale or foreign')
  }
  return new PortableEventError(error)
}

// Generated Event bindings cross this lane with the complete binary contract
// identity. Core's EventStore remains the sole dispatcher and ordering truth.
export async function queryPortableEvent(ctx, descriptor, packet) {
  const record = recordOf(ctx)
  if (record.foreign === undefined) {
    throw new TypeError('portable Event bindings require a plugin generation Context')
  }
  const result = await ops.op_context_portable_event_query(record.foreign, descriptor, packet)
  if (result.status === 'error') throw portableEventFailure(record, result.error)
  return result
}

export async function waterfallPortableEvent(ctx, descriptor, packet, tail) {
  const record = recordOf(ctx)
  if (record.foreign === undefined) {
    throw new TypeError('portable Event bindings require a plugin generation Context')
  }
  if (typeof tail !== 'function') throw new TypeError('portable Event waterfall tail must be a function')
  const suspended = await ops.op_context_portable_event_waterfall_start(record.foreign, descriptor, packet)
  if (suspended.status === 'complete') return suspended.packet
  if (suspended.status === 'error') throw portableEventFailure(record, suspended.error)
  if (suspended.status !== 'tail') throw new TypeError('portable Event waterfall did not request its tail')
  let outcome
  try {
    outcome = { status: 'ok', packet: await tail(suspended.packet) }
  } catch (error) {
    try {
      const diagnostic = error instanceof Error ? String(error.message) : String(error)
      const nextReceipt = error instanceof PortableEventError ? error.nextReceipt : undefined
      outcome = Number.isInteger(nextReceipt) && nextReceipt >= 0 && nextReceipt <= 0xffffffff
        ? { status: 'next', receipt: nextReceipt }
        : error?.name === 'PortableEventCodecError'
        || error?.kind === 'listenerDomain'
        || error instanceof PortableEventError
        ? {
            status: 'error',
            code: typeof error?.code === 'string' ? error.code : 'cordis/js-waterfall-tail',
            message: diagnostic,
          }
        : { status: 'panic', diagnostic }
    } catch {
      outcome = {
        status: 'panic',
        diagnostic: 'JavaScript waterfall tail threw an unprintable value',
      }
    }
  }
  let completed
  try {
    completed = await ops.op_context_portable_event_waterfall_resume(suspended.suspension, outcome)
  } catch (error) {
    completed = await ops.op_context_portable_event_waterfall_resume(suspended.suspension, {
      status: 'panic',
      diagnostic: safeDiagnostic(error, 'JavaScript waterfall tail produced an invalid outcome'),
    })
  }
  /* cordis-test-support:waterfall-second-resume */
  if (completed.status === 'error') {
    const failure = portableEventFailure(record, completed.error)
    ops.op_record_trace({ portableEventWaterfallError: completed.error })
    throw failure
  }
  if (completed.status !== 'complete') throw new TypeError('portable Event waterfall did not complete')
  return completed.packet
}

function registerPortableEvent(ctx, descriptor, callback, op) {
  const record = recordOf(ctx)
  if (record.foreign === undefined) {
    throw new TypeError('portable Event bindings require a plugin generation Context')
  }
  if (typeof callback !== 'function') {
    throw new TypeError('portable Event listener must be a function')
  }
  const result = op(record.foreign, descriptor, callback)
  if (result.status === 'error') throw new PortableEventError(result.error)
  let state = 'active'
  return Object.freeze({
    async remove() {
      if (state === 'removed') {
        throw new PortableEventError({
          kind: 'alreadyRemoved',
          message: 'portable Event listener was already removed',
          diagnostic: 'the exact listener registration capability was already consumed',
        })
      }
      const outcome = ops.op_context_portable_event_registration_remove(
        record.foreign,
        result.registration,
      )
      if (outcome === 'removed') {
        state = 'removed'
        return
      }
      if (outcome === 'alreadyRemoved') state = 'removed'
      throw new PortableEventError({
        kind: outcome,
        message: outcome === 'alreadyRemoved'
          ? 'portable Event listener was already removed'
          : 'portable Event listener generation is stale',
        diagnostic: outcome === 'alreadyRemoved'
          ? 'the exact listener registration capability was already consumed'
          : 'the issuing plugin generation no longer owns the listener occurrence',
      })
    },
  })
}

export function onPortableEventQuery(ctx, descriptor, callback) {
  return registerPortableEvent(ctx, descriptor, callback, ops.op_context_portable_event_on_query)
}

export function onPortableEventObserver(ctx, descriptor, callback) {
  return registerPortableEvent(ctx, descriptor, callback, ops.op_context_portable_event_on_observer)
}

export function onPortableEventMapper(ctx, descriptor, callback) {
  return registerPortableEvent(ctx, descriptor, callback, ops.op_context_portable_event_on_mapper)
}

export function onPortableEventAround(ctx, descriptor, callback) {
  return registerPortableEvent(ctx, descriptor, callback, ops.op_context_portable_event_on_around)
}

function isSpecialProperty(prop) {
  return typeof prop === 'symbol'
    || prop === 'prototype'
    || prop === 'then'
    || Number.parseInt(prop).toString() === prop
    || prop.startsWith('_')
}

function serviceHas(record, name, strict = false) {
  if (record.foreign === undefined) {
    if (record.handle === undefined) {
      return typeof name === 'string' && ops.op_foreign_root_service_get(record.rootProjection, name) !== undefined
    }
    return ops.op_context_root_service_has(record.handle, name, strict) === 1
  }
  return ops.op_context_service_has(record.foreign, name, strict) === 1
}

function traceService(ctx, value) {
  const tracker = value?.[symbols.tracker]
  if (!tracker) return value
  if (Object.hasOwn(value, symbols.shadow)) return Object.getPrototypeOf(value)
  const useSite = ctx[symbols.shadow] ? Object.getPrototypeOf(ctx) : ctx
  const defSite = value[tracker.property]
  const shadow = () => useSite.extend({ [symbols.shadow]: defSite[symbols.shadow] ?? defSite })
  const methodReceivers = new WeakSet()
  const proxy = new Proxy(value, {
    get(target, key, receiver) {
      if (key === symbols.original) return target
      if (key === tracker.property) return useSite
      if (typeof key === 'symbol' || tracker.noShadow) return Reflect.get(target, key, receiver)
      // Nested calls retain the shadow captured at admission. In particular,
      // Promise observers can release an admitted run after its caller unloads.
      const methodReceiver = methodReceivers.has(receiver)
        ? receiver
        : withProps(receiver, { [tracker.property]: shadow() })
      methodReceivers.add(methodReceiver)
      const member = Reflect.get(target, key, methodReceiver)
      if (member?.[symbols.tracker]) return traceService(useSite, member)
      if (typeof member !== 'function') return member
      return new Proxy(member, {
        apply(method, self, args) {
          return traceService(useSite, Reflect.apply(method, self === receiver ? methodReceiver : self, args))
        },
      })
    },
    apply(target, receiver, args) {
      const invoke = target[symbols.invoke]
      if (typeof invoke !== 'function') return Reflect.apply(target, receiver, args)
      const methodReceiver = withProps(proxy, { [tracker.property]: shadow() })
      methodReceivers.add(methodReceiver)
      return Reflect.apply(invoke, methodReceiver, args)
    },
  })
  return proxy
}

function pendingChildMetadata(record) {
  return record?.fiber.childHandle && record.fiber.state === FiberState.Pending &&
    (!ops.op_context_child_restart_direct || pendingChildViews.has(record.fiber))
}

function serviceGet(ctx, name, strict = false) {
  const raw = rawRecord(ctx)
  if (pendingChildMetadata(raw) && !ops.op_foreign_context_validate(raw.foreign)) {
    // A Pending Fiber still has its parent view for read-only reflection.
    const parent = raw.fiber.parent
    return ctx[Context.isolate][name] === parent[Context.isolate][name]
      ? serviceGet(parent, name, strict)
      : undefined
  }
  const record = recordOf(ctx)
  if (record.foreign === undefined && record.handle === undefined) {
    return typeof name === 'string' ? ops.op_foreign_root_service_get(record.rootProjection, name) : undefined
  }
  const value = record.foreign === undefined
    ? ops.op_context_root_service_get(record.handle, name)
    : ops.op_context_service_get(record.foreign, name, strict)
  return traceService(ctx, value)
}

function serviceSet(ctx, name, value) {
  const record = recordOf(ctx)
  const status = record.foreign === undefined
    ? ops.op_context_root_service_set(record.handle, name, value)
    : ops.op_context_service_set(record.foreign, name, value)
  if (status === 0) return true
  if (status === 2) {
    throw new Error(`cannot set property "${name}" in multiple fibers`)
  }
  throw new Error(`cannot set property "${name}" without provide`)
}

function serviceProvide(ctx, name, value) {
  const record = recordOf(ctx)
  if (record.foreign === undefined) {
    const token = ops.op_context_root_service_provide(record.handle, name, value)
    if (token === 0) throw new Error(`service "${name}" has already been registered`)
    return async function disposeProvidedRootService() {
      if (!ops.op_context_root_service_remove(token)) return
      const affected = [...childFibers.values()].filter((fiber) =>
        Object.prototype.hasOwnProperty.call(fiber.inject, name))
      for (const fiber of affected) {
        const claimed = ops.op_context_child_dispose_claimed()
        if (claimed) await settleClaimedChildEffects(claimed.child, claimed)
        await ops.op_context_child_ready(fiber.childHandle)
      }
    }
  }
  const status = ops.op_context_service_provide(record.foreign, name, value)
  if (status === 1) {
    throw new Error(`service "${name}" has already been registered`)
  }
  if (status !== 0) {
    throw new Error(`cannot provide service "${name}"`)
  }
  // Invocation of the public disposer belongs to the later Effect ticket.
  // Core already owns and drains the exact publication occurrence.
  return function disposeProvidedService() {
    return undefined
  }
}

function serviceAccessor(ctx, name) {
  if (name === 'get') {
    return function get(service, strict = true) {
      return serviceGet(ctx, String(service), strict)
    }.bind(undefined)
  }
  if (name === 'set') {
    return function set(service, value) {
      serviceSet(ctx, String(service), value)
    }.bind(undefined)
  }
  return function provide(service, value) {
    const name = String(service)
    const record = recordOf(ctx)
    const dispose = serviceProvide(ctx, name, value)
    const rootIsolate = rawRecord(record.root).isolate
    if (!Object.hasOwn(rootIsolate, name)) rootIsolate[name] = Symbol(name)
    const key = record.isolate[name]
    let store = reflectedServices.get(record.root)
    if (!store) reflectedServices.set(record.root, store = Object.create(null))
    const projection = { ctx, name, get value() { return serviceGet(ctx, name) } }
    store[key] = projection
    const remove = () => {
      if (store[key] === projection) delete store[key]
      return dispose()
    }
    if (record.foreign === undefined) return remove
    return ctx.effect(
      () => nodeHost ? remove : async () => remove(),
      `ctx.provide(${JSON.stringify(service)})`,
    )
  }.bind(undefined)
}

function mixinResolve(ctx, name, forWrite = false) {
  const record = recordOf(ctx)
  if (record.foreign === undefined) return undefined
  return ops.op_context_mixin_resolve(record.foreign, name, forWrite)
}

function mixinGet(ctx, mixin) {
  const source = serviceGet(ctx, mixin.source)
  if (source === undefined) {
    throw new Error(`cannot get property "${mixin.source}" without inject`)
  }
  const value = Reflect.get(source, mixin.key, source)
  return typeof value === 'function' ? value.bind(source) : value
}

const GeneratorFunction = function* () {}.constructor
const AsyncGeneratorFunction = async function* () {}.constructor

export function isConstructor(callback) {
  if (!callback.prototype) return false
  if (callback instanceof GeneratorFunction) return false
  if (AsyncGeneratorFunction !== Function && callback instanceof AsyncGeneratorFunction) return false
  return true
}

function resolveComponent(component) {
  try {
    if (typeof component === 'function') return { callback: component, target: component }
    if (component && typeof component === 'object' && typeof component.apply === 'function') {
      return { callback: component.apply, target: component }
    }
  } catch {}
  throw new Error(
    'invalid component, expect function or object with an "apply" method, received ' +
      typeof component,
  )
}

function registryIdentity(rootProjection, callback, create) {
  let identities = registryIdentities.get(callback)
  if (!identities) {
    if (!create) return
    identities = new Map()
    registryIdentities.set(callback, identities)
  }
  let identity = identities.get(rootProjection)
  if (identity !== undefined && !ops.op_registry_identity_exists(identity)) {
    identities.delete(rootProjection)
    identity = undefined
  }
  if (identity === undefined && create) {
    identity = ops.op_registry_identity_new(rootProjection)
    identities.set(rootProjection, identity)
  }
  return identity
}

function registryRuntime(identity, callback, target) {
  let runtime = registryRuntimes.get(identity)
  if (runtime) return runtime
  let name = target.name
  if (name === 'apply') name = undefined
  runtime = {
    name,
    callback,
    target,
    Config: target.Config,
    get fibers() {
      return ops.op_registry_fibers(identity)
        .map(value => childFibers.get(String(value)))
        .filter(Boolean)
    },
  }
  registryRuntimes.set(identity, runtime)
  return runtime
}

function installRegistry(target, rootProjection) {
  Object.defineProperty(target, 'registry', {
    get() {
      let registry = registryViews.get(this)
      if (registry === undefined) {
        registry = createRegistry(this, rootProjection)
        registryViews.set(this, registry)
      }
      return registry
    },
  })
}

function createRegistry(ctx, rootProjection) {
  return {
    ctx,
    plugin(component, config) {
      return startContextPlugin(ctx, component, config, true)
    },
    use(component, config) {
      return this.plugin(component, config)
    },
    inject(deps, callback) {
      return this.plugin({ inject: deps, apply: callback, name: callback.name })
    },
    get size() {
      return ops.op_registry_size(rootProjection)
    },
    resolve(component) {
      try {
        return resolveComponent(component).callback
      } catch {
        return undefined
      }
    },
    get(component) {
      let resolved
      try {
        resolved = resolveComponent(component)
      } catch {
        return undefined
      }
      const identity = registryIdentity(rootProjection, resolved.callback, false)
      if (identity === undefined) return undefined
      const forwarded = ops.op_registry_identity_resolve(rootProjection, identity)
      if (!forwarded || !ops.op_registry_identity_live(forwarded)) return undefined
      return registryRuntimes.get(forwarded)
    },
    has(component) {
      return this.get(component) !== undefined
    },
    replace(oldComponent, newComponent) {
      const source = resolveComponent(oldComponent)
      const target = resolveComponent(newComponent)
      const sourceIdentity = registryIdentity(rootProjection, source.callback, true)
      const targetIdentity = registryIdentity(rootProjection, target.callback, true)
      const forwardedSource = ops.op_registry_identity_resolve(rootProjection, sourceIdentity)
      const sourceRuntime = registryRuntimes.get(forwardedSource)
      const fibers = sourceRuntime ? [...sourceRuntime.fibers] : []
      const targetRuntime = registryRuntime(targetIdentity, target.callback, target.target)
      const inject = resolveInject(target.target.inject)
      const replaceChildren = ops.op_registry_replace_children
      const admitted = replaceChildren
        ? replaceChildren(rootProjection, sourceIdentity, targetIdentity,
            fibers.map(fiber => fiber.childHandle), requiredInjectNames(inject))
        : ops.op_registry_identity_replace(rootProjection, sourceIdentity, targetIdentity)
      if (!admitted) throw new Error('component replacement admission failed')
      if (!fibers.length) return fibers
      for (const fiber of fibers) {
        fiber.runtime = targetRuntime
        fiber.inject = inject
        if (replaceChildren) settleChildActivation(fiber, fiber.childHandle)
        else beginChildOperation(fiber, 2, targetIdentity)
      }
      if (ops.op_registry_identity_release_if_empty(forwardedSource)) {
        registryRuntimes.delete(forwardedSource)
      }
      recordChildProjectionResources()
      return fibers
    },
  }
}

function registryRealmBindings(ctx, root) {
  const isolate = ctx[Context.isolate]
  const rootIsolate = root[Context.isolate]
  let realms = registryRealms.get(root)
  if (!realms) registryRealms.set(root, realms = new WeakMap())
  const bindings = Object.create(null)
  for (const name in isolate) {
    const realm = isolate[name]
    if (realm === undefined || realm === rootIsolate[name]) continue
    const registered = typeof realm === 'symbol' ? Symbol.keyFor(realm) : undefined
    if (registered !== undefined) {
      bindings[name] = `registered:${registered}`
    } else if (typeof realm === 'symbol' || (typeof realm === 'object' && realm !== null) || typeof realm === 'function') {
      if (!realms.has(realm)) realms.set(realm, `local:${++nextRegistryRealm}`)
      bindings[name] = realms.get(realm)
    } else {
      bindings[name] = `label:${typeof realm}:${String(realm)}`
    }
  }
  return bindings
}

function requiredInjectNames(inject) {
  return Object.entries(inject)
    .filter(([, options]) => options?.required !== false)
    .map(([service]) => service)
}

function startContextPlugin(parent, component, config, registryCall) {
  const resolved = resolveComponent(component)
  const raw = rawRecord(parent)
  if (registryCall && raw?.foreign !== undefined && !ops.op_foreign_context_validate(raw.foreign)) {
    throw new CordisError(CordisError.Code.INACTIVE_EFFECT, 'cannot create effect on inactive context')
  }
  const record = recordOf(parent)
  const rootProjection = record.rootProjection ?? ops.op_foreign_context_root_projection(record.foreign)
  const identity = registryIdentity(rootProjection, resolved.callback, true)
  const forwardedIdentity = ops.op_registry_identity_resolve(rootProjection, identity)
  const runtime = registryRuntimes.get(forwardedIdentity)
    ?? registryRuntime(forwardedIdentity, resolved.callback, resolved.target)
  const { target } = runtime
  let name = target.name
  if (name === 'apply') name = undefined
  const inject = resolveInject(target.inject)
  const required = requiredInjectNames(inject)
  const loaderPlan = !!target[Symbol.for('cordis.loader.entry')]
  const realms = registryCall ? registryRealmBindings(parent, record.root) : null
  const child = record.foreign === undefined
    ? ops.op_context_child_start_explicit(record.handle, forwardedIdentity, name ?? '', required, loaderPlan)
    : ops.op_context_child_start_foreign(record.foreign, forwardedIdentity, name ?? '', required, loaderPlan, realms)
  if (child === 0n) throw new Error('child Fiber admission failed')
  // Cordis child Fibers inherit the calling Context, including scope metadata
  // on an extended Context used to call use() or inject().
  const context = ops.op_host_context_factory()(child, inject, undefined, parent)
  const fiber = context.fiber
  fiber.parent = parent
  fiber.registryCall = registryCall
  fiber.config = config
  fiber.inject = inject
  fiber.runtime = runtime
  childFibers.set(String(child), fiber)
  if (ops.op_context_child_restart_direct) pendingChildViews.add(fiber)
  recordChildProjectionResources()
  settleChildActivation(fiber, child)
  if (registryCall && record.foreign !== undefined) {
    try {
      for (const callback of dispatchForeignCallbacks(parent, 'emit', ['internal/plugin', fiber])) {
        callback(fiber)
      }
    } catch (error) {
      Promise.resolve(fiber.dispose()).catch(reason => parent.logger.error(reason))
      throw error
    }
  }
  const wrapped = Object.create(fiber)
  wrapped.then = (onFulfilled, onRejected) => {
    return fiber.await().then(onFulfilled, onRejected)
  }
  return wrapped
}

function assertFiberActive(fiber) {
  if (fiber.uid !== null) return
  throw new CordisError(CordisError.Code.INACTIVE_EFFECT, 'cannot create effect on inactive context')
}

function invokeChild(fiber) {
  const { callback, target } = fiber.runtime
  const config = fiber.resolveConfig(fiber.config)
  const versions = fiberConfigVersions.get(fiber)
  if (versions) versions.applied = versions.committed
  fiber.effectiveConfig = config
  let cleanup
  if (isConstructor(callback)) {
    const instance = new callback(fiber.ctx, config)
    for (const hook of instance?.[symbols.initHooks] ?? []) hook()
    cleanup = instance?.[symbols.init]?.()
  } else {
    const result = Reflect.apply(callback, target === callback ? undefined : target, [fiber.ctx, config])
    if (fiber.registryCall || target !== callback) cleanup = result
    else if (isThenable(result)) {
      // A function component can create children during async apply.
      // Settle that apply before Core publishes the parent as active.
      return Promise.resolve(result).then(() => {})
    }
  }
  if (cleanup !== undefined) {
    return fiber.ctx.effect(() => cleanup, `${fiber.name}.cleanup`)
  }
}

function settleChildActivation(fiber, child) {
  busyFibers.add(fiber)
  const settlement = Promise.resolve().then(async () => {
    const admission = await ops.op_context_child_wait_activation(child)
    if (admission !== 'pending') pendingChildViews.delete(fiber)
    if (typeof admission === 'bigint') {
      const previous = rawRecord(fiber.ctx).foreign
      retireChildTimers(previous)
      ops.op_context_child_retire_projection(previous)
      ops.op_host_context_factory()(admission, fiber.inject, undefined, fiber.parent, fiber)
    } else if (admission !== 'activated') {
      const disposal = fiberDisposals.get(fiber)
      if (disposal) return disposal.then(() => fiber)
      if (admission === 'disposed' || admission === 'pending') return fiber
      throw new Error('child Fiber activation admission failed')
    }
    const activation = { fiber, open: true }
    try {
      const previous = activationScope.enter(activation)
      let initialization
      try {
        initialization = runWithTimerOwner(rawRecord(fiber.ctx).foreign, () => invokeChild(fiber))
      } finally {
        core.setAsyncContext(previous)
      }
      if (initialization) await initialization
    } catch (error) {
      if (ops.op_context_child_fail_direct) {
        // Bun's Core-owned journal drains the rejected generation after the
        // apply reply is withdrawn; there is no guest-side claim protocol.
        const acknowledged = ops.op_context_child_fail_direct(child)
        retireChildTimers(rawRecord(fiber.ctx).foreign)
        if (acknowledged) await ops.op_context_child_ready(child)
        throw error
      }
      const diagnostic = safeDiagnostic(error, 'JavaScript child activation threw an unprintable value')
      if (!ops.op_context_child_fail_begin(child, diagnostic)) {
        throw new Error('child Fiber failure settlement failed', { cause: error })
      }
      try {
        await drainClaimedChildGeneration(child)
      } finally {
        retireChildTimers(child)
      }
      if (!ops.op_context_child_fail_finish(child)) {
        throw new Error('child Fiber failure settlement failed', { cause: error })
      }
      throw error
    } finally {
      activation.open = false
    }
    if (!await ops.op_context_child_finish(child)) {
      throw new Error('child Fiber activation failed')
    }
    await ops.op_context_child_ready(child)
    const disposal = fiberDisposals.get(fiber)
    return disposal ? disposal.then(() => fiber) : fiber
  })
  fiberSettlements.set(fiber, settlement)
  settlement.catch(() => {})
  settlement.finally(() => {
    if (fiberSettlements.get(fiber) === settlement) busyFibers.delete(fiber)
  }).catch(() => {})
  return settlement
}

/** Resume apply for a child whose next generation was admitted by Core. */
export function reactivateHostChild(child) {
  const fiber = childFibers.get(String(child))
  if (!fiber) {
    ops.op_context_child_fail_direct(child)
    return
  }
  settleChildActivation(fiber, child)
}

function beginChildOperation(fiber, operation, registryIdentity = 0) {
  if (ops.op_context_child_restart_direct && operation !== 2) {
    if (!ops.op_context_child_restart_direct(fiber.childHandle)) {
      throw new Error('Bun child restart was not admitted')
    }
    return settleChildActivation(fiber, fiber.childHandle)
  }
  const checked = ops.op_context_child_operation_check(
    fiber.childHandle,
    operation,
    registryIdentity,
  )
  if (!checked.started) throw new Error(checked.error)
  const settlement = Promise.resolve().then(async () => {
    // Official Registry replacement stops each disposer chain on its first
    // failure while waiting for all effects before activating the new target.
    await drainChildGeneration(fiber.childHandle, operation === 2)
    retireChildTimers(fiber.childHandle)
    const result = ops.op_context_child_operation_start(
      fiber.childHandle,
      operation,
      registryIdentity,
    )
    if (!result.started) throw new Error(result.error)
    ops.op_host_context_factory()(fiber.childHandle)
    return settleChildActivation(fiber, fiber.childHandle)
  })
  fiberSettlements.set(fiber, settlement)
  busyFibers.add(fiber)
  settlement.catch(() => {})
  settlement.finally(() => {
    if (fiberSettlements.get(fiber) === settlement) busyFibers.delete(fiber)
  }).catch(() => {})
  return settlement
}

// Each inherited Context proxy has its own service lookup. Inspect the
// ordinary prototype chain before resolving services on the current receiver.
function hasContextProperty(target, key) {
  for (let current = target; current; current = Object.getPrototypeOf(current)) {
    current = contextTargets.get(current) ?? current
    if (Object.hasOwn(current, key)) return true
  }
  return false
}

function proxyHandler(proxyOf) {
  return {
    get(target, key, receiver) {
      const ctx = rawRecord(receiver) ? receiver : proxyOf()
      const raw = rawRecord(ctx)
      if (key === 'fiber') {
        if (!raw) throw new TypeError('invalid Cordis Context receiver')
        return raw.fiber
      }
      if (key === Context.root) return raw.root
      if (key === Context.isolate) return raw.isolate
      if (key === Context.intercept) return raw.intercept
      if (isSpecialProperty(key)) return Reflect.get(target, key, receiver)
      if (hasContextProperty(target, key)) {
        const value = Reflect.get(target, key, receiver)
        // Cordis mixes bound event methods from EventsService into Context.
        // A dispatch facade can retain a method without its Context receiver.
        if (raw.foreign !== undefined && value === contextAugmentation[key]
            && ['on', 'once', 'emit', 'parallel', 'serial', 'bail', 'waterfall'].includes(key)) {
          return value.bind(ctx)
        }
        return value
      }
      if (accessorNames.has(key)) return serviceAccessor(ctx, key)
      const record = recordOf(ctx)
      const mixin = mixinResolve(ctx, key)
      if (mixin) return mixinGet(ctx, mixin)
      if (record.foreign === undefined && record.handle === undefined) return serviceGet(ctx, key)
      if (serviceHas(record, key)) return serviceGet(ctx, key)
      throw new Error(`cannot get property "${key}" without inject`)
    },
    set(target, key, value, receiver) {
      const ctx = rawRecord(receiver) ? receiver : proxyOf()
      const record = recordOf(ctx)
      if (isSpecialProperty(key)) return Reflect.set(target, key, value, receiver)
      if (rootAccessors.get(record.root)?.has(key)) {
        return Reflect.set(target, key, value, receiver)
      }
      const mixin = mixinResolve(ctx, key, true)
      if (mixin) {
        const source = serviceGet(ctx, mixin.source)
        if (source === undefined) {
          throw new Error(`cannot get property "${mixin.source}" without inject`)
        }
        return Reflect.set(source, mixin.key, value, source)
      }
      return serviceSet(ctx, key, value)
    },
    has(target, key) {
      if (hasContextProperty(target, key)) return true
      if (isSpecialProperty(key)) return false
      if (accessorNames.has(key)) return true
      const record = recordOf(proxyOf())
      if (record.foreign !== undefined && mixinResolve(proxyOf(), key)) return true
      return serviceHas(record, key)
    },
  }
}

function assertSupportedEvent(name) {
  if (name !== 't040/event-modes'
    && name !== 't041/bail'
    && name !== 't041/waterfall'
    && name !== 't042/listener-routing'
    && name !== 't043/mutation-emit'
    && name !== 't043/mutation-parallel'
    && name !== 't043/mutation-query'
    && name !== 't043/mutation-waterfall'
    && name !== 't044/around-next') {
    throw new TypeError(`unsupported event in the fixed fixture bridge: ${String(name)}`)
  }
}

function eventName(name) {
  return typeof name === 'symbol' ? Symbol.keyFor(name) ?? name.description : String(name)
}

const localEventSymbols = new WeakMap()
const foreignListenerRouting = new WeakMap()
let nextEventSymbol = 0

function foreignEventKey(name) {
  if (typeof name !== 'symbol') return `string/${JSON.stringify(String(name))}`
  const registered = Symbol.keyFor(name)
  if (registered !== undefined) return `registered/${JSON.stringify(registered)}`
  if (!localEventSymbols.has(name)) localEventSymbols.set(name, ++nextEventSymbol)
  return `symbol/${localEventSymbols.get(name)}`
}

function registerForeignListener(ctx, instance, name, listener, options, once) {
  const callback = function (...args) {
    return runWithTimerOwner(instance, () => Reflect.apply(listener, this, args))
  }
  const global = !!options.global
  foreignListenerRouting.set(callback, { ctx, global, once })
  return ops.op_foreign_event_on(
    instance, foreignEventKey(name), callback, !!options.prepend, global, once,
  )
}

function selectForeignListeners(instance, event, receiver, filter) {
  const selected = []
  let epoch = 0
  let length = 1
  // Array.filter captures the original length and reads each position live.
  for (let index = 0; index < length; index++) {
    const candidate = ops.op_foreign_event_candidate(instance, event, epoch, index)
    if (!candidate) break
    const [list, size, id] = candidate
    if (!epoch) {
      epoch = list
      length = size
    }
    const callback = ops.op_event_callback(id)
    const routing = foreignListenerRouting.get(callback)
    if (routing.global || !filter || filter.call(receiver, routing.ctx)) {
      selected.push({ id, callback, ...routing })
    }
  }
  return selected
}

function startForeignEmit(instance, name, receiver, args) {
  const filter = receiver?.[Context.filter]
  const event = foreignEventKey(name)
  const selected = filter ? selectForeignListeners(instance, event, receiver, filter) : null
  const selection = selected?.map(({ id }) => id) ?? null
  if (ops.op_foreign_event_emit_sync) {
    ops.op_foreign_event_emit_sync(instance, event, selection, receiver, args)
    return { status: 'done' }
  }
  return ops.op_foreign_event_emit(instance, event, selection)
}

function dispatchForeignCallbacks(ctx, type, input) {
  const { thisArg, name, args } = resolveDispatch(input)
  if (typeof name !== 'string' || !name.startsWith('internal/')) {
    ctx.emit('internal/dispatch', type, name, args, thisArg)
  }
  const event = foreignEventKey(name)
  const { foreign } = recordOf(ctx)
  if (foreign === undefined) throw new TypeError('events.dispatch requires a foreign Context')
  return selectForeignListeners(foreign, event, thisArg, thisArg?.[Context.filter])
    .map(({ id, callback, ctx: listenerContext, once }) => (...callbackArgs) => {
      const owner = rawRecord(listenerContext).foreign
      if (ops.op_foreign_context_validate(owner)) {
        if (once ? ops.op_event_off(id) : foreignListenerIsRegistered(owner, event, id)) {
          return Reflect.apply(callback, thisArg, callbackArgs)
        }
      }
      if (type === 'waterfall') return callbackArgs.at(-1)()
    })
}

function foreignListenerIsRegistered(instance, event, id) {
  if (ops.op_foreign_event_is_registered) return ops.op_foreign_event_is_registered(instance, event, id)
  let epoch = 0
  for (let index = 0; ; index++) {
    const candidate = ops.op_foreign_event_candidate(instance, event, epoch, index)
    if (!candidate) return false
    if (candidate[2] === id) return true
    epoch = candidate[0]
  }
}

function assertExactEvent(name, expected) {
  if (name !== expected) {
    throw new TypeError(`unsupported event for the fixed dispatch mode: ${String(name)}`)
  }
}

function invocationDiagnostic(error) {
  try {
    return `${error?.name ?? 'Error'}: ${error?.message ?? String(error)}`
  } catch {
    return 'JavaScript listener threw'
  }
}

function invocationOutcome(invocation, answered, failed = false, error) {
  return {
    id: invocation.id,
    answered,
    failed,
    diagnostic: failed ? invocationDiagnostic(error) : '',
  }
}

function resolveDispatch(args) {
  const first = args[0]
  const thisArg = typeof first === 'object' || typeof first === 'function'
    ? args.shift()
    : null
  const name = args.shift()
  return { thisArg, name, args }
}

function routingHandle(thisArg) {
  if (thisArg === null) return 0
  return records.get(thisArg)?.handle ?? 0
}

function assertWaterfallStep(step, expected, failure) {
  if (step.status === 'failed') throw failure ? failure.error : new Error('core waterfall dispatch failed')
  if (expected === undefined) {
    if (step.status !== 'complete') throw new Error(`unexpected waterfall terminal: ${step.status}`)
    return
  }
  if (step.status !== 'next' || step.continuation?.id !== expected) {
    throw new Error(`unexpected waterfall continuation: ${step.status}`)
  }
  if (step.continuation.failed) throw failure ? failure.error : new Error(step.continuation.diagnostic)
}

function invokeWaterfall(step, args, tail, expected) {
  if (step.status === 'complete') return tail()
  if (step.status === 'failed') throw new Error('core waterfall dispatch failed')
  if (step.status === 'next') {
    assertWaterfallStep(step, expected)
    return tail()
  }
  if (step.status !== 'pending' || step.invocations.length !== 1) {
    throw new Error('core waterfall dispatch did not select exactly one listener')
  }
  const invocation = step.invocations[0]
  if (invocation.kind !== 'around') throw new Error('core waterfall selected a non-Around listener')
  const callback = ops.op_event_callback(invocation.callback)
  const next = () => invokeWaterfall(
    ops.op_event_next(step.session, invocation.id),
    args,
    tail,
    invocation.id,
  )
  let result
  try {
    result = callback(...args, next)
  } catch (error) {
    const resumed = ops.op_event_resume(step.session, [invocationOutcome(invocation, false, true, error)])
    assertWaterfallStep(resumed, expected, { error })
    throw error
  }
  if (result !== null && (typeof result === 'object' || typeof result === 'function') && typeof result.then === 'function') {
    Promise.resolve(result).then(
      () => assertWaterfallStep(
        ops.op_event_resume(step.session, [invocationOutcome(invocation, false)]),
        expected,
      ),
      error => assertWaterfallStep(
        ops.op_event_resume(step.session, [invocationOutcome(invocation, false, true, error)]),
        expected,
        { error },
      ),
    ).catch(() => {})
    return result
  }
  const resumed = ops.op_event_resume(step.session, [invocationOutcome(invocation, false)])
  assertWaterfallStep(resumed, expected)
  return result
}

function makeContext(parent, kind, label, value) {
  const record = rawRecord(parent)
  // A child can acquire its generation after plugin() returns. An extended
  // view only attaches metadata and retains the same authority check at use.
  const parentRecord = kind === 'extend' && pendingChildMetadata(record) ? record : recordOf(parent)
  let handle = parentRecord.foreign === undefined
    ? ops.op_context_derive(parentRecord.handle, kind, label ?? '')
    : undefined
  // Official Context views remain usable as metadata after their lifecycle is
  // terminal. A zero handle therefore produces no new core capability.
  if (handle === 0) handle = undefined
  const context = Object.create(parent)
  const isolate = Object.create(parentRecord.isolate)
  const intercept = Object.create(parentRecord.intercept)
  if (kind === 'isolate') {
    Object.defineProperty(isolate, label, { value: value ?? Symbol(label), enumerable: true })
  }
  if (kind === 'intercept') {
    Object.defineProperty(intercept, label, { value, enumerable: true })
  }
  records.set(context, {
    parent,
    foreign: parentRecord.foreign,
    handle,
    rootProjection: parentRecord.rootProjection,
    root: parentRecord.root,
    fiber: parentRecord.fiber,
    isolate,
    intercept,
  })
  return context
}

function isThenable(value) {
  return value !== null
    && (typeof value === 'object' || typeof value === 'function')
    && typeof value.then === 'function'
}

function throwEffectFailures(errors) {
  if (errors.length === 1) throw errors[0]
  if (errors.length > 1) {
    const messages = errors.map(error => {
      try {
        return String(error)
      } catch {
        return '<unprintable failure>'
      }
    })
    throw new AggregateError(errors, `Effect cleanup failed: ${messages.join(', ')}`)
  }
}

function drainEffect(token, withOwner, stopOnFailure = false) {
  const errors = []
  let task
  const settleFailures = (result) => Promise.resolve(result).then(
    () => throwEffectFailures(errors),
    (error) => {
      errors.push(error)
      throwEffectFailures(errors)
    },
  )
  while (ops.op_effect_child_has(token)) {
    const child = ops.op_effect_child_take(token)
    const dispose = (...args) => withOwner(() => Reflect.apply(child, undefined, args))
    if (task) {
      if (stopOnFailure) {
        task = Promise.resolve(task).then(dispose)
        continue
      }
      if (!ops.op_effect_child_has(token)) {
        const disposeLast = (value) => {
          let result
          try {
            result = dispose(value)
          } catch (error) {
            errors.push(error)
            throwEffectFailures(errors)
          }
          return errors.length ? settleFailures(result) : result
        }
        return Promise.resolve(task).then(disposeLast, (error) => {
          errors.push(error)
          return disposeLast(undefined)
        })
      }
      task = Promise.resolve(task).then(dispose, (error) => {
        errors.push(error)
        return dispose(undefined)
      })
    } else {
      try {
        const result = dispose()
        if (isThenable(result)) task = result
      } catch (error) {
        if (stopOnFailure) throw error
        errors.push(error)
      }
    }
  }
  if (task) return errors.length ? settleFailures(task) : task
  throwEffectFailures(errors)
}

function finishEffect(token, withOwner, stopOnFailure) {
  let result
  try {
    result = drainEffect(token, withOwner, stopOnFailure)
  } catch (error) {
    ops.op_effect_finish(token)
    throw error
  }
  if (isThenable(result)) {
    return Promise.resolve(result).finally(() => ops.op_effect_finish(token))
  }
  ops.op_effect_finish(token)
  return result
}

async function settleClaimedChildEffects(child, step, stopOnFailure) {
  if (step.error) throw new Error(step.error)
  if (step.done) return step.failures
  const pending = step.tokens.map((token) => {
    const effect = ops.op_effect_callback_take(token)
    try {
      return Promise.resolve(effect(stopOnFailure))
    } catch (error) {
      return Promise.reject(error)
    }
  })
  const outcomes = await Promise.all(pending.map((promise) => promise.then(
    () => ({ failed: false, diagnostic: '' }),
    (error) => ({
      failed: true,
      diagnostic: safeDiagnostic(error, 'JavaScript Effect cleanup threw an unprintable value'),
    }),
  )))
  if (!ops.op_context_child_effect_resolve(child, step.tokens, outcomes)) {
    throw new Error('child Effect outcome settlement failed')
  }
}

async function runClaimedChildEffects(child, stopOnFailure = false) {
  const step = await ops.op_context_child_effect_step(child)
  return settleClaimedChildEffects(child, step, stopOnFailure)
}

async function drainClaimedChildGeneration(child) {
  if (!ops.op_context_child_effect_count(child)) return
  await runClaimedChildEffects(child)
}

async function drainChildGeneration(child, stopOnFailure) {
  if (!ops.op_context_child_effect_close_begin(child)) return
  while (true) {
    const failures = await runClaimedChildEffects(child, stopOnFailure)
    if (failures) return failures
  }
}

export class Context {
  static root = symbols.root
  static effect = symbols.effect
  static filter = symbols.filter
  static isolate = symbols.isolate
  static intercept = symbols.intercept

  static is(value) {
    return !!value?.[Context.is]
  }

  static {
    if (!nodeHost) {
      for (const name of ['root', 'events', 'reflect', 'accessor']) delete this.prototype[name]
    }
  }

  get root() {
    return recordOf(this).root
  }

  get events() {
    return { dispatch: (type, input) => dispatchForeignCallbacks(this, type, input) }
  }

  get reflect() {
    const ctx = this
    const { root } = recordOf(ctx)
    return {
      notify(names, filter = (target, name) => target[Context.isolate][name] === ctx[Context.isolate][name]) {
        // Core service publication drives dependency rechecks. Forward the
        // observer notification with the same scope filter as Cordis.
        for (const name of names) {
          const receiver = Object.create(ctx)
          Object.defineProperty(receiver, Context.filter, { value: target => filter(target, name) })
          ctx.emit(receiver, 'internal/service', name, serviceGet(ctx, name))
        }
      },
      store: { ...reflectedServices.get(root) },
      props: Object.fromEntries(
        [...accessorNames, ...(rootAccessors.get(root) ?? [])].map(name => [name, { type: 'accessor' }]),
      ),
    }
  }

  accessor(name, descriptor) {
    const { root } = recordOf(this)
    name = String(name)
    if (Reflect.has(root, name)) throw new TypeError(`Context property "${name}" already exists`)
    Object.defineProperty(root, name, {
      configurable: true,
      get: descriptor.get,
      set: descriptor.set,
    })
    let names = rootAccessors.get(root)
    if (!names) {
      names = new Set()
      rootAccessors.set(root, names)
    }
    names.add(name)
    let registered = true
    return () => {
      if (!registered) return
      registered = false
      names.delete(name)
      Reflect.deleteProperty(root, name)
    }
  }

  constructor(token) {
    if (token === internal) return
    const target = this
    let proxy
    const isolate = Object.create(null)
    const intercept = Object.create(null)
    const handle = ops.op_context_new()
    const rootProjection = ops.op_context_handle_root_projection(handle)
    let rootDisposal
    const fiber = {
      uid: 0,
      state: 2,
      ctx: undefined,
      get name() {
        return 'root'
      },
      async dispose() {
        if (rootDisposal) return await rootDisposal
        const record = recordOf(proxy)
        // `childFibers` is only an opaque projection index: each disposer asks
        // Rust core to claim and drive the actual lifecycle transition.
        rootDisposal = (async () => {
          const owned = [...childFibers.values()].filter((child) => child.rootProjection === record.rootProjection)
          await Promise.all(owned.map(child => child.dispose()))
          if (!ops.op_context_root_dispose(record.handle)) throw new TypeError('stale Context handle')
          timerOwnership?.retire(proxy)
          roots.delete(record.rootProjection)
          recordChildProjectionResources()
        })()
        return await rootDisposal
      },
    }
    proxy = new Proxy(target, proxyHandler(() => proxy))
    contextTargets.set(proxy, target)
    fiber.ctx = proxy
    fiber.parent = proxy
    target[symbols.isolate] = isolate
    target[symbols.intercept] = intercept
    target[symbols.root] = proxy
    target.baseUrl = undefined
    target.fiber = fiber
    installRegistry(target, rootProjection)
    target.logger = new LoggerService()
    records.set(proxy, {
      handle,
      rootProjection,
      root: proxy,
      fiber,
      isolate,
      intercept,
    })
    roots.set(rootProjection, proxy)
    recordChildProjectionResources()
    return proxy
  }

  extend(meta = {}) {
    const shadow = Reflect.getOwnPropertyDescriptor(this, symbols.shadow)?.value
    const context = makeContext(this, 'extend', '', undefined)
    for (const key of Reflect.ownKeys(meta)) {
      Object.defineProperty(context, key, Reflect.getOwnPropertyDescriptor(meta, key))
    }
    if (!shadow) return context
    const outer = Object.assign(Object.create(context), { [symbols.shadow]: shadow })
    records.set(outer, recordOf(context))
    return outer
  }

  isolate(name, label) {
    return makeContext(this, 'isolate', name, label)
  }

  intercept(name, config) {
    return makeContext(this, 'intercept', name, config)
  }

  mixin(source, mixins) {
    const record = recordOf(this)
    if (record.foreign === undefined) {
      throw new Error('cannot register a mixin without a plugin Fiber')
    }
    const entries = Array.isArray(mixins)
      ? mixins.map((key) => [String(key), String(key)])
      : Object.entries(mixins).map(([key, target]) => [String(target), key])
    const registration = ops.op_context_mixin_register(record.foreign, String(source), entries)
    if (registration.conflict !== null) {
      throw new Error(`property "${registration.conflict}" is already declared as accessor`)
    }
    let active = true
    const disposeMixin = function disposeMixin() {
      if (!active) return
      active = false
      ops.op_context_mixin_remove(record.foreign, registration.token)
    }
    const wrapper = function mixinEffect() {
      return disposeMixin()
    }
    Object.defineProperty(wrapper, symbols.effect, {
      value: {
        label: `ctx.mixin(${JSON.stringify(String(source))})`,
        children: entries.map(([target]) => ({
          label: `ctx.accessor(${JSON.stringify(target)})`,
          children: [],
        })),
      },
    })
    wrapper.then = (onFulfilled, onRejected) => {
      return Promise.resolve(disposeMixin).then(onFulfilled, onRejected)
    }
    return wrapper
  }

  use(component, config) {
    return startContextPlugin(this, component, config, false)
  }

  effect(execute, label = 'anonymous') {
    const raw = rawRecord(this)
    if (raw?.fiber) assertFiberActive(raw.fiber)
    const record = recordOf(this)
    const token = record.foreign === undefined
      ? ops.op_context_root_effect_open(record.handle)
      : ops.op_effect_open(record.foreign)
    const withOwner = (callback) => runWithTimerOwner(record.foreign ?? record.root, callback)
    const meta = { label, children: [] }
    let task
    const collect = (value) => {
      if (typeof value === 'function') {
        if (!ops.op_effect_child_push(token, value)) {
          throw new TypeError('stale effect token')
        }
        if (value[Context.effect]) meta.children.push(value[Context.effect])
      } else if (value !== undefined && value !== null) {
        throw new TypeError('Invalid effect')
      }
    }
    let active = true
    try {
      const result = withOwner(execute)
      if (typeof result === 'function' || result === undefined || result === null) {
        collect(result)
      } else if (typeof result !== 'object') {
        throw new TypeError('Invalid effect')
      } else if ('then' in result) {
        task = withOwner(() => Promise.resolve(result).then(collect))
      } else if (Symbol.iterator in result) {
        withOwner(() => {
          const iterator = result[Symbol.iterator]()
          while (true) {
            const item = iterator.next()
            collect(item.value)
            if (item.done) break
          }
        })
      } else if (Symbol.asyncIterator in result) {
        const iterator = withOwner(() => result[Symbol.asyncIterator]())
        task = withOwner(async () => {
          await Promise.resolve()
          let done = false
          try {
            while (active) {
              const item = await iterator.next()
              done = !!item.done
              collect(item.value)
              if (done) return
            }
          } finally {
            if (!done) await iterator.return?.()
          }
        })
      } else {
        throw new TypeError('Invalid effect')
      }
    } catch (error) {
      active = false
      let cleanup
      try {
        cleanup = drainEffect(token, withOwner)
      } catch (cleanupError) {
        ops.op_effect_disarm(token)
        ops.op_effect_finish(token)
        throwEffectFailures([error, cleanupError])
      }
      if (cleanup) {
        cleanup = Promise.resolve(cleanup)
        // Keep asynchronous rollback owned by the scope while reporting
        // the setup failure synchronously to the caller.
        if (!ops.op_effect_callback_set(token, () =>
          cleanup.finally(() => ops.op_effect_finish(token)))) {
          ops.op_effect_finish(token)
          void cleanup.catch((cleanupError) => { throwEffectFailures([error, cleanupError]) })
        } else {
          void cleanup.catch(() => {})
        }
      } else {
        ops.op_effect_disarm(token)
        ops.op_effect_finish(token)
      }
      throw error
    }

    const rollback = task?.catch((error) => {
      let cleanup
      try {
        cleanup = drainEffect(token, withOwner)
      } catch (cleanupError) {
        throwEffectFailures([error, cleanupError])
      }
      if (cleanup) {
        return Promise.resolve(cleanup).then(
          () => { throw error },
          cleanupError => throwEffectFailures([error, cleanupError]),
        )
      }
      throw error
    })
    void rollback?.catch(() => {})

    const autoDispose = (stopOnFailure) => {
      if (!active) return
      active = false
      if (task) {
        const settle = () => Promise.resolve(task).then(
          () => finishEffect(token, withOwner, stopOnFailure),
          () => Promise.resolve(rollback).finally(() => ops.op_effect_finish(token)),
        )
        if (record.foreign !== undefined && ops.op_foreign_context_sync_failure(record.foreign)) {
          return Promise.resolve().then(settle)
        }
        return settle()
      }
      return finishEffect(token, withOwner, stopOnFailure)
    }
    if (!ops.op_effect_callback_set(token, autoDispose)) {
      ops.op_effect_disarm(token)
      finishEffect(token, withOwner)
      throw new TypeError('stale effect token')
    }
    const wrapper = () => {
      if (!active) return
      if (!ops.op_effect_disarm(token)) return
      return autoDispose()
    }
    Object.defineProperty(wrapper, Context.effect, {
      value: meta,
      configurable: true,
    })
    const disposeAsync = () => wrapper()
    wrapper.then = async (onFulfilled, onRejected) => {
      return Promise.resolve(task).then(() => disposeAsync, () => rollback).then(onFulfilled, onRejected)
    }
    return wrapper
  }

  inject(deps, callback) {
    return this.use({ inject: deps, apply: callback, name: callback.name })
  }

  plugin(component, config) {
    return this.registry.plugin(component, config)
  }

  on(name, listener, options) {
    const record = recordOf(this)
    if (record.foreign === undefined && !['r5.event', 'nested', 'flow', 'mutation', 'parallel-error', 'double-next'].includes(eventName(name))) assertSupportedEvent(name)
    if (typeof listener !== 'function') throw new TypeError('event listener must be a function')
    if (typeof options !== 'object' || options === null) options = { prepend: !!options }
    const callback = record.foreign === undefined
      ? ops.op_event_on(record.handle, eventName(name), listener, !!options.prepend, !!options.global, false)
      : registerForeignListener(this, record.foreign, name, listener, options, false)
    return () => {
      ops.op_event_off(callback)
    }
  }

  once(name, listener, options) {
    const record = recordOf(this)
    if (record.foreign === undefined && !['r5.event', 'nested', 'flow', 'mutation', 'parallel-error', 'double-next'].includes(eventName(name))) assertSupportedEvent(name)
    if (typeof listener !== 'function') throw new TypeError('event listener must be a function')
    if (typeof options !== 'object' || options === null) options = { prepend: !!options }
    const callback = record.foreign === undefined
      ? ops.op_event_on(record.handle, eventName(name), listener, !!options.prepend, !!options.global, true)
      : registerForeignListener(this, record.foreign, name, listener, options, true)
    return () => {
      ops.op_event_off(callback)
    }
  }

  emit(...input) {
    const { thisArg, name, args } = resolveDispatch(input)
    const key = eventName(name)
    const mode = key === 'r5.event'
      ? 'r5-event-emit'
      : key === 'nested'
        ? 'r5-nested-emit'
        : key === 'mutation'
          ? 'r5-mutation-emit'
          : name === 't042/listener-routing'
      ? 'listener-emit'
      : name === 't043/mutation-emit'
        ? 'mutation-emit'
        : 'emit'
    const record = recordOf(this)
    let step
    if (record.foreign !== undefined) {
      step = startForeignEmit(record.foreign, name, thisArg, args)
    } else if (record.handle === undefined) {
      const anchor = ops.op_foreign_root_event_anchor(record.rootProjection)
      if (!anchor) throw new TypeError('stale foreign root Context')
      step = startForeignEmit(anchor, name, thisArg, args)
    } else {
      if (mode === 'emit') assertExactEvent(name, 't040/event-modes')
      step = ops.op_event_start(record.handle, mode, routingHandle(thisArg))
    }
    let failure
    while (step.status === 'pending') {
      const outcomes = step.invocations.map((invocation) => {
        try {
          Reflect.apply(ops.op_event_callback(invocation.callback), thisArg, args)
          return invocationOutcome(invocation, false)
        } catch (error) {
          failure = { error }
          return invocationOutcome(invocation, false, true, error)
        }
      })
      step = ops.op_event_resume(step.session, outcomes)
    }
    if (step.status === 'failed') {
      if (failure) throw failure.error
      throw new Error('core event dispatch failed')
    }
  }

  async parallel(...input) {
    if (recordOf(this).foreign !== undefined) {
      const name = typeof input[0] === 'string' ? input[0] : input[1]
      const callbacks = dispatchForeignCallbacks(this, 'parallel', input)
      const outcomes = await Promise.allSettled(callbacks.map(async callback => callback(...input)))
      const errors = outcomes.filter(outcome => outcome.status === 'rejected').map(outcome => outcome.reason)
      if (errors.length) throw new AggregateError(errors, `one or more listeners of event "${name}" failed`)
      return
    }
    const { thisArg, name, args } = resolveDispatch(input)
    const mode = eventName(name) === 'parallel-error'
      ? 'r5-parallel-error'
      : name === 't042/listener-routing'
      ? 'listener-parallel'
      : name === 't043/mutation-parallel'
        ? 'mutation-parallel'
        : 'parallel'
    if (mode === 'parallel') assertExactEvent(name, 't040/event-modes')
    let step = ops.op_event_start(recordOf(this).handle, mode, routingHandle(thisArg))
    const errors = []
    while (step.status === 'pending') {
      const offset = errors.length
      errors.length += step.invocations.length
      const outcomes = await Promise.all(step.invocations.map(async (invocation, index) => {
        try {
          await Reflect.apply(ops.op_event_callback(invocation.callback), thisArg, args)
          return invocationOutcome(invocation, false)
        } catch (error) {
          errors[offset + index] = { error }
          return invocationOutcome(invocation, false, true, error)
        }
      }))
      step = ops.op_event_resume(step.session, outcomes)
    }
    if (step.status === 'failed') {
      throw new AggregateError(errors.filter(Boolean).map(failure => failure.error), `one or more listeners of event "${name}" failed`)
    }
  }

  async serial(...input) {
    if (recordOf(this).foreign !== undefined) {
      for (const callback of dispatchForeignCallbacks(this, 'serial', input)) {
        const result = await callback(...input)
        if (isBailed(result)) return result
      }
      return
    }
    const [name, ...args] = input
    const mode = eventName(name) === 'r5.event'
      ? 'r5-event-query'
      : name === 't043/mutation-query' ? 'mutation-query' : 'serial'
    if (mode === 'serial') assertExactEvent(name, 't040/event-modes')
    let step = ops.op_event_start(recordOf(this).handle, mode, 0)
    let answer
    let failure
    while (step.status === 'pending') {
      const outcomes = []
      for (const invocation of step.invocations) {
        try {
          answer = await ops.op_event_callback(invocation.callback)(...args)
          outcomes.push(invocationOutcome(invocation, isBailed(answer)))
        } catch (error) {
          failure = { error }
          outcomes.push(invocationOutcome(invocation, false, true, error))
        }
      }
      step = ops.op_event_resume(step.session, outcomes)
    }
    if (step.status === 'failed') {
      if (failure) throw failure.error
      throw new Error('core event dispatch failed')
    }
    if (step.status === 'answer') return answer
  }

  bail(...input) {
    if (recordOf(this).foreign !== undefined) {
      for (const callback of dispatchForeignCallbacks(this, 'bail', input)) {
        const result = callback(...input)
        if (isBailed(result)) return result
      }
      return
    }
    const [name, ...args] = input
    const mode = eventName(name) === 'r5.event' ? 'r5-event-query' : 'bail'
    if (mode === 'bail') assertExactEvent(name, 't041/bail')
    let step = ops.op_event_start(recordOf(this).handle, mode, 0)
    let answer
    let failure
    while (step.status === 'pending') {
      const outcomes = []
      for (const invocation of step.invocations) {
        try {
          answer = ops.op_event_callback(invocation.callback)(...args)
          outcomes.push(invocationOutcome(invocation, isBailed(answer)))
        } catch (error) {
          failure = { error }
          outcomes.push(invocationOutcome(invocation, false, true, error))
        }
      }
      step = ops.op_event_resume(step.session, outcomes)
    }
    if (step.status === 'failed') {
      if (failure) throw failure.error
      throw new Error('core event dispatch failed')
    }
    if (step.status === 'answer') return answer
  }

  waterfall(...input) {
    const record = recordOf(this)
    if (record.foreign !== undefined) {
      const callbacks = dispatchForeignCallbacks(this, 'waterfall', input)
      const tail = input.pop()
      let index = 0
      const dispatch = () => {
        const callback = callbacks[index++]
        if (!callback) return tail()
        let called = false
        return callback(...input, () => {
          if (called) throw new Error('next() called multiple times')
          called = true
          return dispatch()
        })
      }
      return dispatch()
    }

    const [name, ...args] = input
    const key = eventName(name)
    const mode = key === 'flow'
      ? 'r5-flow'
      : key === 'double-next'
        ? 'r5-double-next'
        : name === 't043/mutation-waterfall'
      ? 'mutation-waterfall'
      : name === 't044/around-next'
        ? 'around-next'
        : 'waterfall'
    if (mode === 'waterfall') assertExactEvent(name, 't041/waterfall')
    const tail = args.pop()
    return invokeWaterfall(
      ops.op_event_start(record.handle, mode, 0),
      args,
      tail,
      undefined,
    )
  }
}

Context.is[Symbol.toPrimitive] = () => isSymbol
Context.prototype[Context.is] = true
Context.prototype[Symbol.for('nodejs.util.inspect.custom')] = function () { return this }

const contextAugmentation = Object.create(Object.getPrototypeOf(Context.prototype))
for (const key of ['mixin', 'use', 'effect', 'inject', 'plugin', 'on', 'once', 'emit', 'parallel', 'serial', 'bail', 'waterfall']) {
  Object.defineProperty(contextAugmentation, key, Object.getOwnPropertyDescriptor(Context.prototype, key))
  delete Context.prototype[key]
}
Object.setPrototypeOf(Context.prototype, contextAugmentation)

if (typeof globalThis.URL === 'undefined') {
  globalThis.URL = class URL {
    constructor(relative, base) {
      const parts = String(base).split('/')
      parts.pop()
      for (const part of String(relative).split('/')) {
        if (!part || part === '.') continue
        if (part === '..') parts.pop()
        else parts.push(part)
      }
      this.href = parts.join('/') + (String(relative).endsWith('/') ? '/' : '')
    }
  }
}
if (typeof globalThis.setTimeout === 'undefined') {
  globalThis.setTimeout = (callback, _delay, ...args) => {
    Promise.resolve().then(() => callback(...args))
    return 0
  }
}

// The host creates only a JavaScript projection of a core-owned generation.
// Service names, realms, occurrences, values and cleanup remain core-owned;
// JavaScript retains only exact generation-scoped V8 value handles.
ops.op_host_context_factory_set((foreign, inject = Object.create(null), environment = Object.create(null), parent, rebound) => {
  const existing = childFibers.get(String(foreign))
  if (existing) return existing.ctx
  const name = ops.op_foreign_context_fiber_name(foreign)
  const rootProjection = ops.op_foreign_context_root_projection(foreign)
  let root = roots.get(rootProjection)
  if (root === undefined) {
    const rootTarget = new Context(internal)
    const isolate = Object.create(null)
    const intercept = Object.create(null)
    root = new Proxy(rootTarget, proxyHandler(() => root))
    contextTargets.set(root, rootTarget)
    rootTarget[symbols.isolate] = isolate
    rootTarget[symbols.intercept] = intercept
    rootTarget[symbols.root] = root
    const rootFiber = { ctx: root, parent: root, uid: 0, state: FiberState.Active }
    rootTarget.baseUrl = undefined
    installRegistry(rootTarget, rootProjection)
    rootTarget.logger = new LoggerService()
    records.set(root, {
      foreign: undefined,
      rootProjection,
      root,
      fiber: rootFiber,
      isolate,
      intercept,
    })
    roots.set(rootProjection, root)
    recordChildProjectionResources()
  }
  const parentRecord = rawRecord(parent ?? root)

  const contextTarget = Object.create(parent ?? root)
  if (environment.baseUrl !== undefined) {
    Object.defineProperty(contextTarget, 'baseUrl', {
      value: environment.baseUrl,
      configurable: true,
    })
  }
  let context
  context = new Proxy(contextTarget, proxyHandler(() => context))
  contextTargets.set(context, contextTarget)
  const fiber = rebound ?? {
    childHandle: foreign,
    rootProjection,
    inject,
    parent: root,
    ctx: context,
    get uid() {
      return ops.op_foreign_context_fiber_uid(rawRecord(fiber.ctx).foreign) || null
    },
    get name() {
      return name
    },
    get state() {
      return ops.op_foreign_context_fiber_state(rawRecord(fiber.ctx).foreign)
    },
    get assertActive() {
      const foreign = rawRecord(fiber.ctx).foreign
      const generation = ops.op_foreign_context_projection_generation(foreign)
      return () => {
        if (!generation || ops.op_foreign_context_projection_generation(foreign) !== generation) {
          throw new CordisError(CordisError.Code.INACTIVE_EFFECT, 'cannot create effect on inactive context')
        }
      }
    },
    async await() {
      // A Pending Fiber has no activation to join until dependencies appear.
      // The background waiter still installs the next Core generation.
      if (!nodeHost || fiber.state !== 0) await fiberSettlements.get(fiber)
      return fiber
    },
    async [Symbol.for('cordis.loader.await-active')]() {
      try {
        await fiberSettlements.get(fiber)
      } catch (error) {
        if (fiber.state !== 4) throw error
      }
      const state = await ops.op_context_child_ready(fiber.childHandle)
      if (state !== 2) {
        const name = ['Pending', 'Loading', 'Active', 'Failed', 'Disposed', 'Unloading'][state]
        throw new Error(`Loader Fiber ${fiber.name} settled as ${name}`)
      }
    },
    async restart() {
      assertFiberActive(fiber)
      if (busyFibers.has(fiber)) await fiberSettlements.get(fiber)
      return beginChildOperation(fiber, 0)
    },
    resolveConfig(config) {
      return resolveConfig(fiber.runtime, config)
    },
    get rawConfig() {
      return fiber.config
    },
    set rawConfig(config) {
      fiber.config = config
    },
    [Context.filter](listenerContext) {
      return listenerContext.fiber === fiber
    },
    update(config, noSave = false) {
      assertFiberActive(fiber)
      const foreign = rawRecord(fiber.ctx).foreign
      const generation = ops.op_foreign_context_projection_generation(foreign)
      const resolved = generation ? fiber.resolveConfig(config) : undefined
      if (!noSave) (generation ? fiber.ctx : root).emit('internal/commit', fiber, config)
      fiber.config = config
      let versions = fiberConfigVersions.get(fiber)
      if (!versions) fiberConfigVersions.set(fiber, versions = { committed: 0, applied: 0 })
      const version = ++versions.committed
      let restarting = false
      const restart = () => {
        restarting = true
        const updateManaged = fiber[Symbol.for('cordis.host.update-managed')]
        if (updateManaged) return updateManaged(config)
        const activate = (targetVersion) => {
          assertFiberActive(fiber)
          if (fiber.state === 2 && versions.applied >= targetVersion) return
          return beginChildOperation(fiber, 1)
        }
        let queued = queuedFiberUpdates.get(fiber)
        if (!queued && !busyFibers.has(fiber)) return activate(version)
        if (!queued || queued.started) {
          const prior = queued?.settlement ?? fiberSettlements.get(fiber)
          const update = { started: false }
          update.settlement = Promise.resolve(prior).catch(() => {}).then(() => {
            update.started = true
            return activate(update.version)
          })
          queuedFiberUpdates.set(fiber, update)
          update.settlement.finally(() => {
            if (queuedFiberUpdates.get(fiber) === update) queuedFiberUpdates.delete(fiber)
          }).catch(() => {})
          queued = update
        }
        queued.version = version
        const activation = activationScope.get()
        // Apply must finish before the restart can acquire Core's lifecycle slot.
        if (!activation?.open || activation.fiber !== fiber) return queued.settlement
      }
      if (!generation) return fiber.state === 0 ? undefined : restart()
      const publish = () => {
        if (!restarting && versions.committed === version &&
          ops.op_foreign_context_projection_generation(foreign) === generation) {
          versions.applied = version
          fiber.effectiveConfig = resolved
        }
      }
      const result = fiber.ctx.waterfall(fiber, 'internal/update', resolved, restart)
      if (result === undefined) return publish()
      return Promise.resolve(result).then(publish)
    },
    dispose() {
      if (ops.op_context_child_dispose_direct) {
        const existing = fiberDisposals.get(fiber)
        if (existing) return existing
        const disposal = ops.op_context_child_dispose_direct(foreign).then(disposed => {
          if (disposed) {
            const projection = rawRecord(fiber.ctx).foreign
            retireChildTimers(projection)
            ops.op_context_child_retire_projection(projection)
            childFibers.delete(String(foreign))
            recordChildProjectionResources()
          }
        })
        fiberDisposals.set(fiber, disposal)
        return disposal
      }
      if (!ops.op_context_child_dispose_begin(foreign)) return
      const disposal = (async () => {
        const claimed = ops.op_context_child_dispose_claimed()
        if (claimed) await settleClaimedChildEffects(claimed.child, claimed)
        while (true) {
          const step = await ops.op_context_child_dispose_step(foreign)
          if (step.done) return step.outcome
          await settleClaimedChildEffects(step.child, step)
        }
      })().then((outcome) => {
        if (outcome.disposed) {
          for (const child of outcome.releasedChildren) {
            retireChildTimers(child)
            childFibers.delete(String(child))
          }
          for (const identity of outcome.releasedRegistryIdentities) registryRuntimes.delete(identity)
        }
        recordChildProjectionResources()
      })
      fiberDisposals.set(fiber, disposal)
      return disposal
    },
  }
  records.set(context, {
    foreign,
    rootProjection,
    root,
    fiber,
    isolate: (parent ?? root)[Context.isolate],
    intercept: (parent ?? root)[Context.intercept],
  })
  if (rebound) fiber.ctx = context
  return context
})
