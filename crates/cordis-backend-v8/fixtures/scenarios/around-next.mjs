import { Context } from 'cordis'

const event = 't044/around-next'

function errorRecord(error) {
  return {
    name: error.name,
    message: error.message,
    errorPrototype: Object.getPrototypeOf(error) === error.constructor.prototype,
  }
}

async function runDoubleNext() {
  const root = new Context()
  const input = { tag: 'double-input' }
  const tailValue = { tag: 'double-tail' }
  const trace = []
  let firstIdentity = false
  let secondError
  let tailHits = 0

  root.on(event, (value, next) => {
    trace.push('listener:start')
    const first = next()
    firstIdentity = first === tailValue
    trace.push('listener:first')
    try {
      next()
    } catch (error) {
      secondError = errorRecord(error)
      trace.push('listener:second-error')
    }
    trace.push('listener:end')
    return first
  })

  const result = root.waterfall(event, input, () => {
    tailHits += 1
    trace.push('tail')
    return tailValue
  })
  await root.fiber.dispose()

  return {
    trace,
    inputIdentity: input.tag === 'double-input',
    firstIdentity,
    resultIdentity: result === tailValue,
    tailHits,
    secondError,
  }
}

async function runStaleNext() {
  const root = new Context()
  const tailValue = { tag: 'stale-tail' }
  const trace = []
  let savedNext
  let tailHits = 0

  root.on(event, (_value, next) => {
    savedNext = next
    trace.push('listener:start')
    const result = next()
    trace.push('listener:end')
    return result
  })

  const result = root.waterfall(event, { tag: 'stale-input' }, () => {
    tailHits += 1
    trace.push('tail')
    return tailValue
  })
  trace.push('waterfall:return')
  await root.fiber.dispose()
  trace.push('fiber:disposed')

  let staleError
  try {
    savedNext()
  } catch (error) {
    staleError = errorRecord(error)
    trace.push('stale:error')
  }

  return {
    trace,
    resultIdentity: result === tailValue,
    tailHits,
    staleError,
  }
}

async function runAsyncStaleNext() {
  const root = new Context()
  const tailValue = { tag: 'async-tail' }
  const trace = []
  let savedNext
  let tailHits = 0

  root.on(event, async (_value, next) => {
    savedNext = next
    trace.push('listener:start')
    const result = next()
    await Promise.resolve()
    trace.push('listener:end')
    return result
  })

  const promise = root.waterfall(event, { tag: 'async-input' }, () => {
    tailHits += 1
    trace.push('tail')
    return tailValue
  })
  const promiseIdentity = promise instanceof Promise
  const result = await promise
  trace.push('waterfall:settled')

  let staleError
  try {
    savedNext()
  } catch (error) {
    staleError = errorRecord(error)
    trace.push('stale:error')
  }
  await root.fiber.dispose()

  return {
    trace,
    promiseIdentity,
    resultIdentity: result === tailValue,
    tailHits,
    staleError,
  }
}

export async function run() {
  return {
    doubleNext: await runDoubleNext(),
    staleNext: await runStaleNext(),
    asyncStaleNext: await runAsyncStaleNext(),
  }
}

export async function runDoubleFailure() {
  const root = new Context()
  root.on(event, (_value, next) => {
    next()
    return next()
  })
  try {
    return root.waterfall(event, { tag: 'double-failure' }, () => 'tail')
  } finally {
    await root.fiber.dispose()
  }
}

export async function runStaleFailure() {
  const root = new Context()
  let savedNext
  root.on(event, (_value, next) => {
    savedNext = next
    return next()
  })
  root.waterfall(event, { tag: 'stale-failure' }, () => 'tail')
  await root.fiber.dispose()
  return savedNext()
}

export { errorRecord }
