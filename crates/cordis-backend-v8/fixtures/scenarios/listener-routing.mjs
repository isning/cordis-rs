import { Context } from 'cordis'

const event = 't042/listener-routing'

function errorRecord(error) {
  return {
    name: error.name,
    message: error.message,
    errorPrototype: Object.getPrototypeOf(error) === error.constructor.prototype,
  }
}

export async function run() {
  const orderRoot = new Context()
  const order = []
  const value = { tag: 'same-value' }
  const identities = []
  const thisValues = []
  const disposeAppend = orderRoot.on(event, function (input) {
    order.push('append')
    identities.push(input === value)
    thisValues.push(this === null)
  })
  const disposePrependA = orderRoot.on(event, function (input) {
    order.push('prepend-a')
    identities.push(input === value)
    thisValues.push(this === null)
  }, true)
  const disposePrependB = orderRoot.on(event, function (input) {
    order.push('prepend-b')
    identities.push(input === value)
    thisValues.push(this === null)
  }, { prepend: true })
  const disposeOnce = orderRoot.once(event, function (input) {
    order.push('once')
    identities.push(input === value)
    thisValues.push(this === null)
  }, { prepend: true })
  orderRoot.emit(event, value)
  orderRoot.emit(event, value)
  const disposerResults = {
    distinct: new Set([disposeAppend, disposePrependA, disposePrependB, disposeOnce]).size === 4,
    onceConsumedUndefined: disposeOnce() === undefined,
    appendFirstUndefined: disposeAppend() === undefined,
    appendSecondUndefined: disposeAppend() === undefined,
    prependAUndefined: disposePrependA() === undefined,
    prependBUndefined: disposePrependB() === undefined,
  }
  await orderRoot.fiber.dispose()

  const nestedRoot = new Context()
  const nestedTrace = []
  const nestedValue = { tag: 'nested-value' }
  const nestedIdentities = []
  const disposeNested = nestedRoot.once(event, (input) => {
    nestedTrace.push('once:start')
    nestedIdentities.push(input === nestedValue)
    nestedRoot.emit(event, input)
    nestedTrace.push('once:end')
  })
  nestedRoot.on(event, (input) => {
    nestedTrace.push('repeat')
    nestedIdentities.push(input === nestedValue)
  })
  nestedRoot.emit(event, nestedValue)
  const nestedConsumedUndefined = disposeNested() === undefined
  await nestedRoot.fiber.dispose()

  const failureRoot = new Context()
  let throwHits = 0
  const disposeThrow = failureRoot.once(event, () => {
    throwHits += 1
    throw new TypeError('once throw')
  })
  let thrown
  try {
    failureRoot.emit(event)
  } catch (error) {
    thrown = errorRecord(error)
  }
  failureRoot.emit(event)
  const throwConsumedUndefined = disposeThrow() === undefined
  await failureRoot.fiber.dispose()

  const rejectionRoot = new Context()
  let rejectionHits = 0
  const disposeRejection = rejectionRoot.once(event, async () => {
    rejectionHits += 1
    throw new RangeError('once rejection')
  })
  let rejected
  try {
    await rejectionRoot.parallel(event)
  } catch (error) {
    rejected = {
      ...errorRecord(error),
      aggregatePrototype: error instanceof AggregateError,
      errors: error.errors.map(errorRecord),
    }
  }
  await rejectionRoot.parallel(event)
  const rejectionConsumedUndefined = disposeRejection() === undefined
  await rejectionRoot.fiber.dispose()

  const concurrentRoot = new Context()
  const concurrentTrace = []
  const concurrentValue = { tag: 'concurrent-value' }
  concurrentRoot.once(event, async (input) => {
    concurrentTrace.push(`start:${input === concurrentValue}`)
    await Promise.resolve()
    concurrentTrace.push('finish')
  })
  const concurrent = await Promise.allSettled([
    concurrentRoot.parallel(event, concurrentValue),
    concurrentRoot.parallel(event, concurrentValue),
  ])
  await concurrentRoot.fiber.dispose()

  const routingRoot = new Context()
  const parent = routingRoot.extend({ label: 'parent' })
  const child = parent.extend({ label: 'child' })
  const sibling = routingRoot.extend({ label: 'sibling' })
  const descendant = child.extend({ label: 'descendant' })
  Object.defineProperty(routingRoot, Context.filter, {
    value: ctx => ctx === routingRoot,
    configurable: true,
  })
  Object.defineProperty(child, Context.filter, {
    value: ctx => ctx === routingRoot || ctx === parent || ctx === child,
    configurable: true,
  })
  Object.defineProperty(sibling, Context.filter, {
    value: ctx => ctx === routingRoot || ctx === sibling,
    configurable: true,
  })
  const routingTrace = []
  const register = (ctx, label, options) => ctx.on(event, function (input) {
    routingTrace.push(`${input}:${label}:${this === child ? 'child' : this === routingRoot ? 'root' : this === sibling ? 'sibling' : this === null ? 'null' : 'other'}`)
  }, options)
  register(routingRoot, 'root')
  register(parent, 'parent')
  register(child, 'child')
  register(sibling, 'sibling')
  register(descendant, 'descendant')
  register(sibling, 'global', { global: true })
  routingRoot.emit(child, event, 'child-route')
  routingRoot.emit(routingRoot, event, 'root-route')
  routingRoot.emit(sibling, event, 'sibling-route')
  routingRoot.emit(event, 'unscoped')
  await routingRoot.fiber.dispose()

  return {
    order: {
      trace: order,
      identities,
      thisValues,
      disposerResults,
    },
    once: {
      nestedTrace,
      nestedIdentities,
      nestedConsumedUndefined,
      throwHits,
      thrown,
      throwConsumedUndefined,
      rejectionHits,
      rejected,
      rejectionConsumedUndefined,
      concurrentTrace,
      concurrentStatuses: concurrent.map(result => result.status),
    },
    routing: routingTrace,
  }
}

export async function runFailure() {
  const root = new Context()
  root.once(event, () => {
    throw new SyntaxError('once activation failed')
  })
  try {
    root.emit(event)
  } finally {
    await root.fiber.dispose()
  }
}
