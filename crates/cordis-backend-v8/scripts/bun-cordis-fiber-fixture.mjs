import assert from 'node:assert/strict'
import { ops } from 'cordis:internal-bridge'

let first
const cleanupOrder = []
const event = 'internal/bun-fixture'
const waterfall = 'internal/bun-waterfall'
const received = []
const filtered = 'internal/bun-filtered'
export async function apply(ctx, config) {
  await Promise.resolve()
  assert.equal(ctx.fiber.name, config.name)
  assert.equal(ctx.fiber.state, 1)
  assert.ok(ctx.fiber.uid > 0)
  assert.equal(Object.hasOwn(globalThis, '__cordisOps'), false)
  assert.equal(Object.hasOwn(globalThis, '__cordisCore'), false)
  assert.equal(Object.hasOwn(globalThis, '__cordisTimerOwnership'), false)
  const handle = ctx.fiber.childHandle
  const name = 'fixture-service'
  const root = ctx[ctx.constructor.root]
  if (config.webStartup) {
    ctx.provide('webStartup', config.webStartup)
    return
  }
  if (config.isolated) {
    assert.notEqual(root, first.root)
    assert.throws(() => first.root.emit(event, 'stale'), /stale foreign root Context/)
    root.emit(event, 'isolated')
    assert.deepEqual(received, ['once:first', 'on:first', 'on:second'])
    return
  }
  if (config.consumer) {
    assert.equal(ctx.get(name).read(), 72)
    assert.throws(() => ctx.set(name, {}), /multiple fibers/)
    assert.equal(ctx.get(name).read(), 72)
    root.emit(event, 'first')
    await ctx.serial(event, 'second')
    assert.deepEqual(received, ['once:first', 'on:first', 'on:second'])
    const receiver = { [ctx.constructor.filter]: () => false }
    const args = { marker: 1 }
    ctx.emit(receiver, filtered, receiver, args)
    assert.equal(args.marker, 2)
    assert.equal(await ctx.waterfall(waterfall, async () => 'tail'), 'prepend:[tail]')
    return
  }
  ctx.on(filtered, () => assert.fail('filtered listener ran'))
  ctx.on(filtered, function (receiver, args) {
    assert.equal(this, receiver)
    args.marker++
  }, { global: true })
  ctx.on(waterfall, async (next) => `[${await next()}]`)
  ctx.on(waterfall, async (next) => `prepend:${await next()}`, { prepend: true })
  ctx.on(event, (value) => { received.push(`on:${value}`) })
  ctx.once(event, (value) => { received.push(`once:${value}`) }, { prepend: true })
  const off = ctx.on(event, () => assert.fail('manually removed listener dispatched'))
  off()
  const nested = 'internal/bun-nested'
  const calls = []
  ctx.once(nested, () => {
    calls.push('once')
    ctx.emit(nested)
  })
  const offDuring = ctx.on(nested, () => {
    calls.push('on')
    offDuring()
    removeLater()
  })
  const removeLater = ctx.on(nested, () => assert.fail('withdrawn listener ran'))
  ctx.emit(nested)
  assert.deepEqual(calls, ['once', 'on'])
  const error = new Error('emit fixture error')
  ctx.once(nested, () => { throw error })
  assert.throws(() => ctx.emit(nested), thrown => thrown === error)
  const service = { read: () => 71 }
  assert.equal(ctx.get(name, false), undefined)
  if (first) assert.deepEqual(cleanupOrder, ['manual', 'second', 'first'])
  ctx.provide(name, service)
  const dispose = ctx.effect(() => () => { cleanupOrder.push('manual') })
  dispose()
  dispose()
  ctx.effect(function* () {
    yield () => { cleanupOrder.push('first') }
    yield async () => {
      await new Promise(resolve => setTimeout(resolve, 0))
      cleanupOrder.push('second')
    }
  })
  assert.equal(ops.op_context_service_provide(handle, name, {}), 1)
  assert.equal(ctx.get(name), undefined)
  assert.equal(ctx.get(name, false), service)
  assert.equal(ops.op_context_service_has(handle, name, false), 1)
  const replacement = { read: () => 72 }
  ctx.set(name, replacement)
  assert.equal(ctx.get(name, false), replacement)
  const assertActive = ctx.fiber.assertActive
  assertActive()
  if (first) {
    assert.equal(ctx.fiber.uid, first.uid)
    assert.throws(first.assertActive, /inactive context/)
    assert.throws(() => first.ctx.get(name), /stale/)
  } else {
    first = { ctx, root, uid: ctx.fiber.uid, assertActive }
  }
}
