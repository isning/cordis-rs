import { Context, Service } from 'cordis'

export async function run() {
  const root = new Context()
  const trace = []

  function FunctionPlugin(_ctx, config) {
    trace.push(['function:start', config.value])
    return () => trace.push(['function:stop'])
  }

  const ObjectPlugin = {
    name: 'ObjectPlugin',
    apply(_ctx, config) {
      trace.push(['object:start', config.value])
      return () => trace.push(['object:stop'])
    },
  }

  class ConstructorPlugin {
    constructor(_ctx, config) {
      this.config = config
      trace.push(['constructor:new', config.value])
    }

    [Service.init]() {
      trace.push(['constructor:init', this.config.value])
      return () => trace.push(['constructor:stop'])
    }
  }

  const f1 = await root.use(FunctionPlugin, { value: 1 })
  const f2 = await root.use(ObjectPlugin, { value: 2 })
  const f3 = await root.use(ConstructorPlugin, { value: 3 })
  const nested = await root.use(async (ctx) => {
    await ctx.use(function Child() {
      trace.push(['child:start'])
      return () => trace.push(['child:stop'])
    })
  })

  const before = {
    states: [f1.state, f2.state, f3.state, nested.state],
    registrySize: root.registry.size,
    names: [f1.name, f2.name, f3.name],
  }
  await nested.dispose()
  await Promise.all([f1.dispose(), f2.dispose(), f3.dispose()])
  const after = { registrySize: root.registry.size, states: [f1.state, f2.state, f3.state, nested.state] }
  await root.fiber.dispose()
  return { trace, before, after }
}
