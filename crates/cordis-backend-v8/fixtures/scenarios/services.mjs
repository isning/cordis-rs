import { Context, Service } from 'cordis'

const tick = () => new Promise(resolve => setTimeout(resolve, 0))

export async function run() {
  const root = new Context()
  const object = { marker: Symbol.for('r5.service.marker') }
  const disposeObject = root.provide('plain', object)
  const identity = root.get('plain') === object && root.plain === object

  class Callable extends Service {
    constructor(ctx) {
      super(ctx, 'callable')
    }

    [Service.invoke](value) {
      return value * 2
    }

    get kind() {
      return 'callable-service'
    }
  }

  const provider = await root.use(Callable)
  const callable = {
    result: root.callable(4),
    kind: root.callable.kind,
    type: typeof root.callable,
    instance: root.callable instanceof Callable,
    serviceInstance: root.callable instanceof Service,
  }

  let activations = 0
  const consumer = root.inject(['late'], () => {
    activations++
    return () => { activations-- }
  })
  await tick()
  const beforeProvide = { state: consumer.state, activations }
  const lateValue = { value: 42 }
  const disposeLate = root.provide('late', lateValue)
  await consumer
  const afterProvide = { state: consumer.state, activations, identity: root.get('late') === lateValue }
  await disposeLate()
  await tick()
  const afterWithdraw = { state: consumer.state, activations }

  await consumer.dispose()
  await provider.dispose()
  await disposeObject()
  await root.fiber.dispose()
  return { identity, callable, beforeProvide, afterProvide, afterWithdraw }
}
