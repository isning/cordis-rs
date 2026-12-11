import assert from 'node:assert/strict'

export async function apply(ctx) {
  let applied = 0
  const waiting = {
    inject: ['registry-late'],
    apply() { applied++ },
  }
  const pending = ctx.registry.plugin(waiting)
  assert.equal(pending.state, 0)
  await pending.dispose()
  assert.equal(pending.uid, null)

  const unsubscribe = ctx.on('internal/plugin', fiber => {
    if (fiber.runtime?.callback === waiting.apply && fiber.uid !== null) {
      throw new Error('registry admission rejected')
    }
  }, { global: true })
  assert.throws(() => ctx.registry.plugin(waiting), /registry admission rejected/)
  unsubscribe()
  const provider = ctx.registry.plugin(child => {
    child.provide('registry-late', true)
  })
  await provider
  assert.equal(applied, 0)
  await provider.dispose()

  const observed = []
  let started
  let unblock
  const entered = new Promise(resolve => { started = resolve })
  const blocked = new Promise(resolve => { unblock = resolve })
  const updating = ctx.registry.plugin(async (child, config) => {
    child.on('internal/update', input => { observed.push(input.value) })
    observed.push(config.value)
    await child.fiber.update({ value: 1 })
    started()
    await blocked
  }, { value: 0 })
  await entered
  assert.deepEqual(observed, [0, 1])
  const first = updating.update({ value: 2 })
  const second = updating.update({ value: 3 })
  assert.deepEqual(observed, [0, 1, 2, 3])
  unblock()
  await Promise.all([updating, first, second])
  assert.deepEqual(observed, [0, 1, 2, 3])
  if ('effectiveConfig' in updating) assert.equal(updating.effectiveConfig.value, 3)
  await updating.dispose()

  const reloads = []
  let loading
  let finishLoading
  const initialApply = new Promise(resolve => { loading = resolve })
  const finishInitialApply = new Promise(resolve => { finishLoading = resolve })
  const reloading = ctx.registry.plugin(async (_child, config) => {
    reloads.push(config.value)
    if (config.value === 0) {
      loading()
      await finishInitialApply
    }
  }, { value: 0 })
  await initialApply
  const reloadFirst = reloading.update({ value: 1 })
  const reloadSecond = reloading.update({ value: 2 })
  finishLoading()
  await Promise.all([reloading, reloadFirst, reloadSecond])
  assert.deepEqual(reloads, [0, 2])
  if ('effectiveConfig' in reloading) assert.equal(reloading.effectiveConfig.value, 2)
  await reloading.dispose()

  for (let i = 0; i < 30; i++) {
    const isolated = ctx.isolate('registry-private')
    const owner = isolated.registry.plugin(child => {
      child.provide('registry-private', i)
    })
    await owner
    const dependent = isolated.registry.plugin({
      inject: ['registry-private'],
      apply(child) { assert.equal(child.get('registry-private'), i) },
    })
    await dependent
    await dependent.dispose()
    await owner.dispose()
    const count = globalThis.__cordisOps?.op_test_child_realm_count
    if (count) assert.equal(count(), 0)
  }

  ctx.provide('registry-spawner', {
    async spawn() {
      const session = ctx.registry.plugin(async child => {
        child.on('registry-session-event', () => {})
        child.effect(() => () => {})
        setInterval(() => {}, 60_000)
        await child.registry.plugin(nested => {
          nested.on('registry-session-event', () => {})
          nested.effect(() => () => {})
          setInterval(() => {}, 60_000)
        })
      })
      await session
      return session.state
    },
  })
}
