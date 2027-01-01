// Minimal-profile @cordisjs/loader projection. Entry identity and lifecycle
// reside in Rust; JavaScript keeps only the current asynchronous coordination.

import { Context } from 'cordis'
import { ops } from 'cordis:internal-bridge'

const loaderEntry = Symbol.for('cordis.loader.entry')


export class Entry {
  constructor(projection) { this._projection = projection }
  static isOuter() {}
  static key() {}
  static merge() {}
  _applyIntercept() {}
  _blocked() {}
  _dispose() {}
  _evaluationContext() {}
  _hasOuter() {}
  _import() {}
  _init() {}
  _parentDisabled() {}
  _patchContext() {}
  _reconcile() {}
  _registered() {}
  _reportImport() {}
  _resolveDisabled() {}
  _resolveInject() {}
  _start() {}
  get context() { return undefined }
  get disabled() { return false }
  dispose() {}
  evaluate() {}
  getLocation() {}
  get id() { return this._projection?.id }
  init() {}
  locateExpr() {}
  refresh() {}
  traceValidation() {}
  update() {}
}

export class EntryGroup {
  static key() {}
  _reject() {}
  get context() { return undefined }
  create() {}
  getOuterStack() {}
  remove() {}
  stop() {}
  unlink() {}
  update() {}
}

export class EntryTree {
  static sep = '/'
  constructor(context, baseUrl) {
    this._context = context
    this._baseUrl = baseUrl
    this._inFlight = new Set()
  }
  #track(promise) {
    const settled = Promise.resolve(promise).then(() => undefined, () => undefined)
    this._inFlight.add(settled)
    settled.finally(() => {
      this._inFlight.delete(settled)
    })
  }
  await() {
    if (this._inFlight.size === 0) return Promise.resolve()
    return Promise.all([...this._inFlight]).then(() => undefined)
  }
  get context() { return this._context }
  async create(options) {
    const id = String(options.id)
    const name = String(options.name)
    const task = (async () => {
      const namespace = await import(new URL(name, this._baseUrl).href)
      const component = namespace.default
      Object.defineProperty(component, loaderEntry, { value: true, configurable: true })
      const fiber = await this._context[Context.root].use(component, options.config)
      if (!ops.op_loader_entry_insert(id, name, fiber.childHandle)) {
        await fiber.dispose()
        throw new Error(`duplicate Loader entry: ${id}`)
      }
      return id
    })()
    this.#track(task)
    return task
  }
  ensureId() {}
  entries() { return ops.op_loader_entry_entries().map(entryProjection)[Symbol.iterator]() }
  getLocation() {}
  getTasks() {}
  import() {}
  locateExpr() {}
  remove(id) {
    const projection = ops.op_loader_entry_resolve(String(id))
    if (!projection) return
    const fiber = ops.op_host_context_factory()(projection.child).fiber
    const task = Promise.resolve(fiber.dispose()).then(() => {
      ops.op_loader_entry_remove(String(id))
    })
    this.#track(task)
  }
  resolve(id) {
    const projection = ops.op_loader_entry_resolve(String(id))
    return projection ? entryProjection(projection) : undefined
  }
  resolveGroup() {}
  update(id, change) {
    const projection = ops.op_loader_entry_resolve(String(id))
    if (!projection) throw new Error(`unknown Loader entry: ${id}`)
    const fiber = ops.op_host_context_factory()(projection.child).fiber
    const task = Promise.resolve(fiber.update(change.config))
    this.#track(task)
    return task
  }
}

function entryProjection(projection) {
  const entry = new Entry(projection)
  entry.innerFiber = ops.op_host_context_factory()(projection.child).fiber
  return entry
}

export class EntryValidationError extends TypeError {
  name = 'EntryValidationError'
  constructor(issues) { super(formatIssues('invalid entry options', issues)); this.issues = issues }
}
export class ModuleNotFoundError extends Error {
  name = 'ModuleNotFoundError'; code = 'ERR_MODULE_NOT_FOUND'
  constructor(specifier, message) { super(message); this.specifier = specifier }
}
export class Realm {
  constructor() { this.store = Object.create(null) }
  access(key, create = false) {
    if (create) return this.store[key] ??= Symbol(`${key}${this.suffix}`)
    return this.store[key] ?? Symbol(`${key}${this.suffix}`)
  }
  delete(key) { delete this.store[key] }
  get size() { return Object.keys(this.store).length }
}
export class LocalRealm extends Realm {
  constructor(entry) { super(); this.entry = entry }
  get suffix() { return '#' + this.entry.options.id }
}
export class GlobalRealm extends Realm {
  constructor(label) { super(); this.label = label }
  get suffix() { return '@' + this.label }
}
export class Group { static initial = true; static [Symbol.for('cordis.group')] = true; [Symbol.for('cordis.init')]() {} }

export class Loader {
  constructor(ctx, config = {}) {
    ctx.provide('loader', new EntryTree(ctx, config.baseUrl))
  }
  [Symbol.for('cordis.check')]() {}
  commit() {}
  locate() {}
  showLog() {}
  unwrapExports() {}
}

const EVALUATE_WRAPPER = '<cordis:evaluate>'
const evaluateWrapper = new Function('ctx', 'expr', `
  with (ctx) {
    return eval(expr)
  }
//# sourceURL=${EVALUATE_WRAPPER}`)
let evaluateCounter = 0
const framePattern = /^(\s+at )(?:(.+) \((.+):(\d+):(\d+)\)|(.+):(\d+):(\d+))$/
function parseFrame(line) {
  const denoEval = line.match(/^(\s+at )(.+) \((.+), <anonymous>:(\d+):(\d+)\)$/)
  if (denoEval) return { prefix: denoEval[1], name: denoEval[2], file: denoEval[3], line: +denoEval[4], column: +denoEval[5] }
  const match = line.match(framePattern)
  if (!match) return
  const [, prefix, name, file = match[6], row = match[7], column = match[8]] = match
  return { prefix, name, file, line: +row, column: +column }
}
function toOffset(source, line, column) {
  const pattern = /\r\n?|[\n\u2028\u2029]/g
  let start = 0
  for (let i = 1; i < line; i++) { if (!pattern.exec(source)) return; start = pattern.lastIndex }
  return start + column - 1
}
function traceEvaluation(error, expr, marker, trace) {
  if (typeof error?.stack !== 'string') return
  const outer = trace.getOuterStack()
  const start = trace.locate(expr, 0)
  if (!outer.length && !start) return
  const lines = error.stack.split('\n')
  const head = lines.findIndex(line => parseFrame(line))
  if (head === -1) return
  let last = -1
  for (let i = head; i < lines.length; i++) if (parseFrame(lines[i])?.file === marker) last = i
  const cut = lines.findIndex((line, index) => index >= head && index > last && parseFrame(line)?.file === EVALUATE_WRAPPER)
  if (cut === -1) return
  const frames = lines.slice(head, cut).map((line, index) => {
    const frame = parseFrame(line)
    if (frame?.file !== marker) return line
    const offset = toOffset(expr, frame.line, frame.column)
    const location = offset === undefined ? undefined : trace.locate(expr, offset)
    const where = location ? formatLocation(location) : `${frame.file}:${frame.line}:${frame.column}`
    const name = head + index === cut - 1 ? trace.label : frame.name === 'eval' ? undefined : frame.name
    return name ? `${frame.prefix}${name} (${where})` : `${frame.prefix}${where}`
  })
  if (last !== cut - 1) frames.push(start ? `    at ${trace.label} (${formatLocation(start)})` : `    at ${trace.label}`)
  error.stack = [...lines.slice(0, head), ...frames, ...outer].join('\n')
}
export function evaluate(ctx, expr, trace) {
  if (!trace) return evaluateWrapper(ctx, expr)
  const marker = `<cordis:expression#${++evaluateCounter}>`
  try { return evaluateWrapper(ctx, `${expr}\n//# sourceURL=${marker}`) }
  catch (error) { traceEvaluation(error, expr, marker, trace); throw error }
}
export function isJsExpr(value) { return value instanceof Object && typeof value.__jsExpr === 'string' }
export function interpolate(ctx, value, getTrace, path = []) {
  if (isJsExpr(value)) return evaluate(ctx, value.__jsExpr, getTrace?.(path))
  if (!value || typeof value !== 'object') return value
  if (Array.isArray(value)) return value.map((item, index) => interpolate(ctx, item, getTrace, [...path, index]))
  return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, interpolate(ctx, item, getTrace, [...path, key])]))
}
export function swap(target, source) {
  for (const key of Reflect.ownKeys(target)) Reflect.deleteProperty(target, key)
  for (const key of Reflect.ownKeys(source || {})) Reflect.defineProperty(target, key, Reflect.getOwnPropertyDescriptor(source, key))
}
export function formatLocation(location) { return `${location.filename}:${location.line}:${location.column}` }
export function formatIssue(message, location, path) {
  const where = [path, location && formatLocation(location)].filter(Boolean).join(', ')
  return where ? `  - ${message} (at ${where})` : `  - ${message}`
}
export function formatIssues(title, issues, locate) {
  const lines = issues.map(({ message, path }) => formatIssue(message, locate?.(path), path.length ? path.map(String).join('.') : undefined))
  return `${title}:\n${lines.join('\n')}`
}
export function relocate(error, message, frames) { error.message = message; error.stack = [`${error.name}: ${message}`, ...frames].join('\n') }
function isPlainObject(value) { return !!value && typeof value === 'object' && !Array.isArray(value) && !isJsExpr(value) }
export function validateOptions(options, sep, deep = false) {
  if (!isPlainObject(options)) return [{ message: 'entry must be an object', path: [] }]
  const issues = []
  const check = (key, expected, valid, required = false) => {
    const value = options[key]
    if (value == null) { if (required) issues.push({ message: `${key} is required`, path: [key] }) }
    else if (!valid(value)) issues.push({ message: `${key} must be ${expected}`, path: [key] })
  }
  check('id', 'a string', value => typeof value === 'string')
  if (typeof options.id === 'string' && options.id.includes(sep)) issues.push({ message: `id must not contain "${sep}"`, path: ['id'] })
  check('name', 'a string', value => typeof value === 'string', true)
  check('group', 'a boolean', value => typeof value === 'boolean')
  check('disabled', 'a boolean', value => typeof value === 'boolean' || isJsExpr(value))
  if (options.group === true) check('config', 'an array', Array.isArray, true)
  check('inject', 'an array or an object', value => Array.isArray(value) || isPlainObject(value))
  if (Array.isArray(options.inject)) options.inject.forEach((name, index) => { if (typeof name !== 'string') issues.push({ message: `inject.${index} must be a string`, path: ['inject', index] }) })
  check('intercept', 'an object', isPlainObject)
  check('isolate', 'an object', isPlainObject)
  if (isPlainObject(options.isolate)) for (const [name, label] of Object.entries(options.isolate)) if (label !== true && typeof label !== 'string') issues.push({ message: `isolate.${name} must be true or a string`, path: ['isolate', name] })
  if (deep && options.group === true && Array.isArray(options.config)) options.config.forEach((child, index) => validateOptions(child, sep, true).forEach(({ message, path }) => issues.push({ message, path: ['config', index, ...path] })))
  return issues
}
export default Loader
