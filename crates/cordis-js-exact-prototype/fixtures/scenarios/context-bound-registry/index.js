import assert from 'node:assert/strict'
import { Service } from 'cordis'

export async function apply(ctx) {
  const marker = Symbol('entry')
  const owner = ctx.extend({ [marker]: 'entry context' })
  const config = Object.freeze({ value: 42 })
  const order = []

  const component = async (child, input) => {
    assert.equal(child[marker], 'entry context')
    assert.equal(child.registry.ctx, child)
    assert.equal(child.fiber.parent, owner)
    assert.equal(input, config)
    child.provide('registry-probe', 'outer')
    const nestedOwner = ctx.extend()
    Object.setPrototypeOf(nestedOwner, child.isolate('registry-probe'))
    const nested = nestedOwner.registry.plugin(nestedCtx => {
      assert.equal(nestedOwner.fiber, child.fiber)
      assert.equal(nestedCtx.fiber.parent, nestedOwner)
      assert.equal(nestedCtx.get('registry-probe', false), undefined)
      nestedCtx.provide('registry-probe', 'inner')
      assert.equal(nestedCtx.get('registry-probe', false), 'inner')
      order.push('nested apply')
      return () => { order.push('nested dispose') }
    })
    await nested
    assert.equal(child.get('registry-probe', false), 'outer')
    order.push('owner apply')
    return () => { order.push('owner dispose') }
  }

  const registry = owner.registry
  assert.equal(registry.ctx, owner)
  const wrapped = registry.plugin(component, config)
  const fiber = Object.getPrototypeOf(wrapped)
  assert.equal(ctx.registry.get(component), registry.get(component))
  assert.deepEqual(registry.get(component).fibers, [fiber])
  assert.equal(await wrapped, fiber)
  assert.deepEqual(order, ['nested apply', 'owner apply'])
  await fiber.dispose()
  assert.deepEqual(order, ['nested apply', 'owner apply', 'owner dispose', 'nested dispose'])
  assert.equal(registry.has(component), false)

  const work = Promise.withResolvers()
  const drained = Promise.withResolvers()
  const closing = Promise.withResolvers()
  class RunTracker extends Service {
    constructor(providerCtx) {
      super(providerCtx, 'runTracker')
      providerCtx.effect(() => async () => {
        closing.resolve()
        await drained.promise
        order.push('provider drained')
      })
    }

    track() {
      const invocationContext = this.ctx
      return work.promise.catch(() => this.release(invocationContext))
    }

    release(invocationContext) {
      assert.equal(this.ctx, invocationContext)
      order.push('run released')
      drained.resolve()
    }
  }

  const provider = await ctx.use(RunTracker)
  let settlement
  const caller = await ctx.use(callerCtx => {
    settlement = callerCtx.runTracker.track()
    // Attach a handler before disposing so a buggy release fails the assertion below.
    settlement.catch(error => drained.reject(error))
  })
  await caller.dispose()
  const disposal = provider.dispose()
  await closing.promise
  work.reject(new Error('admitted work rejected during disposal'))
  await settlement
  await disposal
  assert.deepEqual(order.slice(-2), ['run released', 'provider drained'])

  const awaitActive = Symbol.for('cordis.loader.await-active')
  const pending = () => ctx.inject(['loader-readiness-probe'], () => {})
  const disposed = pending()
  const disposedAssertion = assert.rejects(disposed[awaitActive](), /settled as Disposed/)
  await disposed.dispose()
  await disposedAssertion

  const waiting = pending()
  assert.equal(waiting.state, 0)
  const ready = waiting[awaitActive]()
  const dependency = await ctx.use(child => { child.provide('loader-readiness-probe', true) })
  await ready
  assert.equal(waiting.state, 2)
  await waiting.dispose()
  await dependency.dispose()

  const failed = ctx.use(() => { throw new Error('bootstrap apply failed') })
  await assert.rejects(failed[awaitActive](), /bootstrap apply failed/)
  await failed.dispose()
}
