import { Context } from 'cordis'

const events = []
let firstDispose
let secondDispose
let applyContext
let applyCount = 0
let enteredApply

function selfDispose(ctx, config) {
  applyCount++
  applyContext = ctx
  events.push(`apply:start:${ctx.fiber.state}:${ctx.fiber.uid}`)
  firstDispose = ctx.fiber.dispose()
  events.push(`dispose:first:${typeof firstDispose?.then}:${ctx.fiber.state}:${ctx.fiber.uid}`)
  secondDispose = ctx.fiber.dispose()
  events.push(`dispose:second:${String(secondDispose)}:${ctx.fiber.state}:${ctx.fiber.uid}`)
  firstDispose.then(() => events.push(`dispose:settled:${ctx.fiber.state}:${ctx.fiber.uid}`))
  enteredApply()
  events.push(`apply:end:${config.id}`)
}

export async function run(root = new Context()) {
  events.length = 0
  firstDispose = undefined
  secondDispose = undefined
  applyContext = undefined
  applyCount = 0
  const entered = new Promise(resolve => {
    enteredApply = resolve
  })

  const config = Object.freeze({ id: 'self' })
  const wrapper = root.use(selfDispose, config)
  const fiber = Object.getPrototypeOf(wrapper)
  const runtime = root.registry.get(selfDispose)
  events.push(`use:return:${fiber.state}:${fiber.uid}`)

  await entered
  events.push('apply:entered')
  const concurrentExternal = fiber.dispose()
  events.push(`dispose:external-concurrent:${String(concurrentExternal)}`)
  await concurrentExternal

  const value = await wrapper
  events.push(`wrapper:settled:${fiber.state}:${fiber.uid}`)
  const firstValue = await firstDispose
  const externalAgain = fiber.dispose()
  events.push(`dispose:external-again:${String(externalAgain)}`)
  await externalAgain

  return {
    events: [...events],
    identities: {
      wrapper: value === fiber,
      context: applyContext === fiber.ctx,
      config: fiber.config === config,
      runtime: fiber.runtime === runtime,
    },
    results: {
      firstThenable: typeof firstDispose?.then === 'function',
      firstPromiseTag: Object.prototype.toString.call(firstDispose),
      firstNativePromise:
        firstDispose instanceof Promise && Promise.resolve(firstDispose) === firstDispose,
      firstValueUndefined: firstValue === undefined,
      secondUndefined: secondDispose === undefined,
      concurrentExternalUndefined: concurrentExternal === undefined,
      externalAgainUndefined: externalAgain === undefined,
    },
    applyCount,
    state: fiber.state,
    uid: fiber.uid,
    registrySize: root.registry.size,
    runtimeFibers: runtime.fibers.length,
  }
}
