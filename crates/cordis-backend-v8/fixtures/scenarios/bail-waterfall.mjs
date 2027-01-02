import { Context } from 'cordis'

const bailEvent = 't041/bail'
const waterfallEvent = 't041/waterfall'

function errorRecord(error) {
  return {
    name: error.name,
    message: error.message,
    errorPrototype: Object.getPrototypeOf(error) === error.constructor.prototype,
  }
}

export async function runBail() {
  const root = new Context()
  const trace = []
  root.on(bailEvent, () => {
    trace.push('false')
    return false
  })
  root.on(bailEvent, () => {
    trace.push('null')
    return null
  })
  root.on(bailEvent, () => {
    trace.push('undefined')
  })
  root.on(bailEvent, () => {
    trace.push('zero')
    return 0
  })
  root.on(bailEvent, () => {
    trace.push('skipped')
    return 'wrong'
  })
  const zero = root.bail(bailEvent, 'zero')

  const objectRoot = new Context()
  const answer = { tag: 'answer' }
  objectRoot.on(bailEvent, () => answer)
  const objectResult = objectRoot.bail(bailEvent)

  const promiseRoot = new Context()
  const promised = Promise.resolve('promised')
  promiseRoot.on(bailEvent, () => promised)
  const promiseResult = promiseRoot.bail(bailEvent)

  const failureRoot = new Context()
  failureRoot.on(bailEvent, () => {
    throw new TypeError('bail stopped')
  })
  let failure
  try {
    failureRoot.bail(bailEvent)
  } catch (error) {
    failure = errorRecord(error)
  }

  const emptyRoot = new Context()
  const empty = emptyRoot.bail(bailEvent)

  await root.fiber.dispose()
  await objectRoot.fiber.dispose()
  await promiseRoot.fiber.dispose()
  await failureRoot.fiber.dispose()
  await emptyRoot.fiber.dispose()

  return {
    zero,
    trace,
    objectIdentity: objectResult === answer,
    promiseIdentity: promiseResult === promised,
    promiseValue: await promiseResult,
    failure,
    emptyUndefined: empty === undefined,
  }
}

export async function runWaterfall() {
  const emptyRoot = new Context()
  const emptyValue = { tag: 'empty-tail' }
  const emptyResult = emptyRoot.waterfall(waterfallEvent, { tag: 'input' }, () => emptyValue)

  const orderRoot = new Context()
  const order = []
  const input = { tag: 'accumulator' }
  const tailValue = { tag: 'tail' }
  const identities = []
  orderRoot.on(waterfallEvent, (value, next) => {
    order.push('outer:start')
    identities.push(value === input)
    const downstream = next()
    order.push('outer:end')
    return { outer: downstream }
  })
  orderRoot.on(waterfallEvent, (value, next) => {
    order.push('inner:start')
    identities.push(value === input)
    const downstream = next()
    order.push('inner:end')
    return { inner: downstream }
  })
  const orderResult = orderRoot.waterfall(waterfallEvent, input, () => {
    order.push('tail')
    return tailValue
  })

  const valuesRoot = new Context()
  const values = []
  for (const value of [false, null, undefined, 0]) {
    const dispose = valuesRoot.on(waterfallEvent, () => value)
    values.push(valuesRoot.waterfall(waterfallEvent, () => 'wrong'))
    dispose()
  }

  const vetoRoot = new Context()
  const veto = { tag: 'veto' }
  let vetoTailHits = 0
  vetoRoot.on(waterfallEvent, () => veto)
  vetoRoot.on(waterfallEvent, () => 'skipped')
  const vetoResult = vetoRoot.waterfall(waterfallEvent, () => {
    vetoTailHits += 1
    return 'wrong'
  })

  const promiseRoot = new Context()
  const promised = Promise.resolve({ tag: 'promised' })
  promiseRoot.on(waterfallEvent, () => promised)
  const promiseResult = promiseRoot.waterfall(waterfallEvent, () => 'wrong')

  const rejectionRoot = new Context()
  const rejection = Promise.reject(new RangeError('waterfall rejected'))
  rejectionRoot.on(waterfallEvent, () => rejection)
  const rejectionResult = rejectionRoot.waterfall(waterfallEvent, () => 'wrong')
  let rejected
  try {
    await rejectionResult
  } catch (error) {
    rejected = errorRecord(error)
  }

  const failureRoot = new Context()
  failureRoot.on(waterfallEvent, () => {
    throw new TypeError('waterfall stopped')
  })
  let failure
  try {
    failureRoot.waterfall(waterfallEvent, () => 'wrong')
  } catch (error) {
    failure = errorRecord(error)
  }

  const reentrantRoot = new Context()
  const reentrantOrder = []
  let nesting = false
  reentrantRoot.on(waterfallEvent, (_value, next) => {
    if (nesting) return next()
    nesting = true
    reentrantOrder.push('outer:before')
    const nested = reentrantRoot.waterfall(waterfallEvent, { nested: true }, () => {
      reentrantOrder.push('nested:tail')
      return 'nested-value'
    })
    reentrantOrder.push(nested)
    nesting = false
    return next()
  })
  const reentrantResult = reentrantRoot.waterfall(waterfallEvent, input, () => {
    reentrantOrder.push('outer:tail')
    return 'outer-value'
  })

  await emptyRoot.fiber.dispose()
  await orderRoot.fiber.dispose()
  await valuesRoot.fiber.dispose()
  await vetoRoot.fiber.dispose()
  await promiseRoot.fiber.dispose()
  await rejectionRoot.fiber.dispose()
  await failureRoot.fiber.dispose()
  await reentrantRoot.fiber.dispose()

  return {
    emptyIdentity: emptyResult === emptyValue,
    order,
    inputIdentities: identities,
    tailIdentity: orderResult.outer.inner === tailValue,
    values: values.map(value => value === undefined ? 'undefined' : value),
    vetoIdentity: vetoResult === veto,
    vetoTailHits,
    promiseIdentity: promiseResult === promised,
    promiseValue: await promiseResult,
    rejectionIdentity: rejectionResult === rejection,
    rejected,
    failure,
    reentrantOrder,
    reentrantResult,
  }
}

export async function run() {
  return {
    bail: await runBail(),
    waterfall: await runWaterfall(),
  }
}

export async function runWaterfallFailure() {
  const root = new Context()
  root.on(waterfallEvent, () => Promise.reject(new TypeError('waterfall activation failed')))
  try {
    return await root.waterfall(waterfallEvent, () => 'wrong')
  } finally {
    await root.fiber.dispose()
  }
}
