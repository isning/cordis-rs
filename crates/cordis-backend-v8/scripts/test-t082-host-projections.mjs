import assert from 'node:assert/strict'
import { AsyncLocalStorage } from 'node:async_hooks'
import { readFile } from 'node:fs/promises'

const active = new Map([[1n, 1], [2n, 2], [3n, 3]])
const lists = new Map()
const callbacks = new Map()
const notifications = []
const loader = {}
let factory
let retirePendingChildren
let terminalProjections = false
let projectionCounts
let counter = 0
let nextChild = 8n

const asyncContext = new AsyncLocalStorage()
globalThis.__cordisCore = {
  AsyncVariable: class {
    get() { return asyncContext.getStore()?.get(this) }
    enter(value) {
      const previous = asyncContext.getStore()
      const current = new Map(previous)
      current.set(this, value)
      asyncContext.enterWith(current)
      return previous
    }
  },
  setAsyncContext(previous) { asyncContext.enterWith(previous) },
}

globalThis.__cordisOps = {
  op_host_facade_loaded() {},
  op_context_portable_provider_dispatcher_set() {},
  op_context_portable_event_dispatcher_set() {},
  op_host_context_factory_set(value) { factory = value },
  op_host_pending_child_retirement_set(value) { retirePendingChildren = value },
  op_host_retired_children_take() { return { children: ['8'], registryIdentities: [] } },
  op_host_retire_terminal_projections() { return terminalProjections },
  op_child_projection_resources(...counts) { projectionCounts = counts },
  op_host_context_factory() { return factory },
  op_registry_identity_new() { return 1 },
  op_registry_identity_exists() { return true },
  op_registry_identity_resolve(_root, identity) { return identity },
  op_registry_fibers() { return [8n, 9n] },
  op_context_child_start_foreign() {
    const child = nextChild++
    active.set(child, 1)
    return child
  },
  op_context_child_wait_activation() { return new Promise(() => {}) },
  op_foreign_context_fiber_name() { return 'test' },
  op_foreign_context_fiber_state() { return 2 },
  op_foreign_context_root_projection(owner) { return owner === 3n ? 2 : 1 },
  op_foreign_root_service_get(root, name) {
    if (root === 1 && name === 'loader') return loader
  },
  op_foreign_context_validate(owner) { return active.has(owner) },
  op_foreign_context_projection_generation(owner) { return active.get(owner) ?? 0 },
  op_foreign_event_on(_owner, event, callback, prepend) {
    const id = ++counter
    callbacks.set(id, { event, callback })
    if (!lists.has(event)) lists.set(event, [])
    lists.get(event)[prepend ? 'unshift' : 'push'](id)
    return id
  },
  op_foreign_event_candidate(_owner, event, _epoch, index) {
    const list = lists.get(event)
    if (list?.[index] !== undefined) return [1, list.length, list[index]]
  },
  op_event_callback(id) { return callbacks.get(id).callback },
  op_event_off(id) {
    const record = callbacks.get(id)
    if (!record) return false
    const list = lists.get(record.event)
    list.splice(list.indexOf(id), 1)
    return callbacks.delete(id)
  },
  op_foreign_root_event_anchor(root) {
    return root === 1 && active.has(1n) ? 1n : 0n
  },
  op_foreign_event_emit(_owner, event) {
    notifications.push(event)
    return { status: 'complete' }
  },
}

const source = await readFile(new URL('../src/host.js', import.meta.url))
const { Context, CordisError } = await import(`data:text/javascript;base64,${source.toString('base64')}`)
const first = factory(1n)
const second = factory(2n)
assert.equal(first.root, second.root)
assert.equal(first.root.loader, loader)
assert.equal(first.root.get('loader'), loader)
assert.equal(factory(3n).root.loader, undefined)
const receiver = { [Context.filter]: context => context === first }
const event = Symbol('event')
const calls = []
const listener = label => function (value) { calls.push([label, this, value]) }
first.on(event, listener('first'))
second.on(event, listener('excluded'))
second.once(event, listener('global'), { global: true, prepend: true })
const remove = first.on(event, listener('removed'))
const input = [receiver, event, 'dispatch payload']
const selected = first.events.dispatch('waterfall', input)
assert.deepEqual(input, ['dispatch payload'])
assert.equal(selected.length, 3)
assert.deepEqual(notifications, ['string/"internal/dispatch"'])
assert.deepEqual(calls, [])
remove()
selected[0]('invocation payload')
selected[1]('invocation payload')
assert.equal(selected[0](() => 'next after once'), 'next after once')
assert.equal(selected[2](() => 'next after removal'), 'next after removal')
assert.deepEqual(calls, [
  ['global', receiver, 'invocation payload'],
  ['first', receiver, 'invocation payload'],
])
first.events.dispatch('emit', ['internal/test'])
assert.equal(notifications.length, 1)

const guard = first.fiber.assertActive
guard()
active.delete(1n)
factory(3n).fiber.assertActive()
assert.throws(guard, error => error.code === CordisError.Code.INACTIVE_EFFECT)
assert.equal(selected[1](() => 'next after retirement'), 'next after retirement')

active.set(1n, 4)
assert.throws(guard, error => error.code === CordisError.Code.INACTIVE_EFFECT)
first.fiber.assertActive()

const route = 'connection/request'
const request = { [Context.filter]: context => context === first }
const steps = []
second.on(route, () => assert.fail('receiver filter admitted an unrelated listener'))
first.on(route, (value, next) => {
  steps.push(value)
  return next()
})
second.once(route, async function (value, next) {
  assert.equal(this, request)
  steps.push('before')
  const result = await next()
  assert.throws(next, /next\(\) called multiple times/)
  steps.push('after')
  return result
}, { global: true, prepend: true })
const tail = () => {
  steps.push('tail')
  return Promise.resolve('response')
}
assert.equal(await first.waterfall(request, route, 'body', tail), 'response')
assert.deepEqual(steps, ['before', 'body', 'tail', 'after'])
steps.length = 0
assert.equal(await first.waterfall(request, route, 'body', tail), 'response')
assert.deepEqual(steps, ['body', 'tail'])

first.root.emit('app-boot/config-reload')
assert.equal(notifications.at(-1), 'string/"app-boot/config-reload"')


function childPlugin() {}
const retiredChild = first.use(childPlugin)
const liveChild = first.use(childPlugin)
const childRuntime = liveChild.runtime
assert.equal(childRuntime, retiredChild.runtime)
assert.equal(childRuntime.fibers.length, 2)
assert.deepEqual(projectionCounts, [1, 2, 2])
active.delete(8n)
retirePendingChildren()
assert.deepEqual(projectionCounts, [1, 1, 2])
assert.equal(childRuntime.fibers[0].ctx, liveChild.ctx)
assert.equal(first.root, second.root)

terminalProjections = true
retirePendingChildren()
assert.deepEqual(projectionCounts, [0, 0, 0])
