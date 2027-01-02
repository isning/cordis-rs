import { Context } from 'cordis'

const firstConfig = Object.freeze({ id: 'first' })
const secondConfig = Object.freeze({ id: 'second' })
const order = []

function shared(ctx, config) {
  order.push(`apply:shared:${config.id}`)
  return {
    context: Context.is(ctx),
    root: ctx[Context.root],
    fiber: ctx.fiber,
    config,
  }
}
function injected(ctx) {
  order.push('apply:injected')
  return {
    context: Context.is(ctx),
    root: ctx[Context.root],
    fiber: ctx.fiber,
  }
}
function invalidComponentError(root) {
  try {
    root.use(null)
    throw new Error('invalid component unexpectedly succeeded')
  } catch (error) {
    return { name: error.name, message: error.message }
  }
}

export async function run(root = new Context()) {
  order.length = 0
  order.push('use:first:before')
  const first = root.use(shared, firstConfig)
  order.push('use:first:after')
  const second = root.use(shared, secondConfig)
  order.push('use:second:after')
  const dependency = root.inject([], injected)
  order.push('inject:after')

  const firstFiber = Object.getPrototypeOf(first)
  const secondFiber = Object.getPrototypeOf(second)
  const dependencyFiber = Object.getPrototypeOf(dependency)
  const sharedRuntime = root.registry.get(shared)
  const injectedRuntime = root.registry.get(injected)
  const sharedFibersBeforeAwait = [...sharedRuntime.fibers]
  const injectedFibersBeforeAwait = [...injectedRuntime.fibers]
  const beforeAwait = {
    firstState: first.state,
    secondState: second.state,
    dependencyState: dependency.state,
    registrySize: root.registry.size,
    sharedRuntimePresent: root.registry.has(shared),
    sharedRuntimeIdentity: sharedRuntime === root.registry.get(shared),
    sharedFiberIdentity:
      sharedFibersBeforeAwait[0] === firstFiber &&
      sharedFibersBeforeAwait[1] === secondFiber,
    injectedRuntimePresent: root.registry.has(injected),
    injectedFiberIdentity: injectedFibersBeforeAwait[0] === dependencyFiber,
  }

  const [awaitedFirst, awaitedSecond, awaitedDependency] = await Promise.all([
    first,
    second,
    dependency,
  ])
  order.push('await:settled')

  const active = {
    distinctFibers:
      firstFiber !== secondFiber &&
      firstFiber !== dependencyFiber &&
      secondFiber !== dependencyFiber,
    wrapperPrototypeIdentity:
      awaitedFirst === firstFiber &&
      awaitedSecond === secondFiber &&
      awaitedDependency === dependencyFiber,
    contextFiberIdentity:
      firstFiber.ctx.fiber === firstFiber &&
      secondFiber.ctx.fiber === secondFiber &&
      dependencyFiber.ctx.fiber === dependencyFiber,
    rootIdentity:
      firstFiber.ctx[Context.root] === root[Context.root] &&
      secondFiber.ctx[Context.root] === root[Context.root] &&
      dependencyFiber.ctx[Context.root] === root[Context.root],
    names: [firstFiber.name, secondFiber.name, dependencyFiber.name],
    states: [firstFiber.state, secondFiber.state, dependencyFiber.state],
    uidsDistinct: new Set([firstFiber.uid, secondFiber.uid, dependencyFiber.uid]).size === 3,
    configsExact:
      firstFiber.config === firstConfig &&
      secondFiber.config === secondConfig &&
      dependencyFiber.config === undefined,
  }

  await first.dispose()
  order.push('dispose:first:settled')
  const sharedFibersAfterFirst = [...sharedRuntime.fibers]
  const afterFirst = {
    firstState: firstFiber.state,
    firstUid: firstFiber.uid,
    registrySize: root.registry.size,
    sharedRuntimeSame: root.registry.get(shared) === sharedRuntime,
    sharedFibers: sharedRuntime.fibers.length,
    sharedRemainingIdentity: sharedFibersAfterFirst[0] === secondFiber,
  }

  await Promise.all([second.dispose(), dependency.dispose()])
  order.push('dispose:remaining:settled')
  const terminal = {
    states: [firstFiber.state, secondFiber.state, dependencyFiber.state],
    uids: [firstFiber.uid, secondFiber.uid, dependencyFiber.uid],
    registrySize: root.registry.size,
    sharedAbsent: !root.registry.has(shared) && root.registry.get(shared) === undefined,
    injectedAbsent: !root.registry.has(injected) && root.registry.get(injected) === undefined,
    oldRuntimeFibers: [sharedRuntime.fibers.length, injectedRuntime.fibers.length],
    oldFiberNames: [firstFiber.name, secondFiber.name, dependencyFiber.name],
  }

  return {
    beforeAwait,
    active,
    afterFirst,
    terminal,
    invalid: invalidComponentError(root),
    order: [...order],
  }
}

export async function runFailure(root = new Context()) {
  const failureOrder = []
  function failing() {
    failureOrder.push('apply:failing')
    throw new Error('child apply failed')
  }

  const child = root.use(failing)
  const fiber = Object.getPrototypeOf(child)
  const runtime = root.registry.get(failing)
  const before = {
    state: fiber.state,
    uidPresent: fiber.uid !== null,
    registrySize: root.registry.size,
    runtimePresent: runtime === root.registry.get(failing),
    fiberIdentity: [...runtime.fibers][0] === fiber,
  }
  let error
  try {
    await child
  } catch (cause) {
    failureOrder.push('await:rejected')
    error = { name: cause.name, message: cause.message }
  }
  const failed = {
    state: fiber.state,
    uidPresent: fiber.uid !== null,
    registrySize: root.registry.size,
    runtimePresent: runtime === root.registry.get(failing),
    fiberIdentity: [...runtime.fibers][0] === fiber,
  }
  await child.dispose()
  failureOrder.push('dispose:settled')
  return {
    before,
    error,
    failed,
    terminal: {
      state: fiber.state,
      uid: fiber.uid,
      registrySize: root.registry.size,
      runtimeAbsent: root.registry.get(failing) === undefined,
      oldRuntimeFibers: runtime.fibers.length,
      oldFiberName: fiber.name,
    },
    order: failureOrder,
  }
}
