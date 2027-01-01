import { Context } from 'cordis'

const event = 't040/event-modes'
const bailEvent = 't041/bail'
const waterfallEvent = 't041/waterfall'

export function errorRecord(error) {
  return {
    name: error.name,
    message: error.message,
    errorPrototype: Object.getPrototypeOf(error) === error.constructor.prototype,
  }
}

async function runEmit() {
  const root = new Context()
  const trace = []
  const failure = new SyntaxError('emit synchronous failure')
  root.on(event, () => {
    trace.push('first:throw')
    throw failure
  })
  root.on(event, () => trace.push('second:skipped'))
  let caught
  try {
    root.emit(event, { tag: 'emit-input' })
  } catch (error) {
    caught = error
    trace.push('caught')
  }
  await root.fiber.dispose()
  return {
    trace,
    sameIdentity: caught === failure,
    error: errorRecord(caught),
  }
}

async function runParallel() {
  const root = new Context()
  const trace = []
  const synchronous = new TypeError('parallel synchronous failure')
  const asynchronous = new RangeError('parallel asynchronous failure')
  root.on(event, () => {
    trace.push('first:throw')
    throw synchronous
  })
  root.on(event, async () => {
    trace.push('second:start')
    await Promise.resolve()
    trace.push('second:reject')
    throw asynchronous
  })
  root.on(event, async () => {
    trace.push('third:start')
    await Promise.resolve()
    trace.push('third:finish')
  })
  const promise = root.parallel(event, { tag: 'parallel-input' })
  const immediate = [...trace]
  let caught
  try {
    await promise
  } catch (error) {
    caught = error
    trace.push('caught')
  }
  await root.fiber.dispose()
  return {
    promiseIdentity: promise instanceof Promise,
    immediate,
    trace,
    aggregateIdentity: caught instanceof AggregateError,
    error: errorRecord(caught),
    orderedIdentities: caught.errors[0] === synchronous && caught.errors[1] === asynchronous,
    errors: caught.errors.map(errorRecord),
  }
}

async function runSerial() {
  const root = new Context()
  const trace = []
  const failure = new URIError('serial asynchronous failure')
  root.on(event, async () => {
    trace.push('first:start')
    await Promise.resolve()
    trace.push('first:false')
    return false
  })
  root.on(event, async () => {
    trace.push('second:start')
    await Promise.resolve()
    trace.push('second:reject')
    throw failure
  })
  root.on(event, () => trace.push('third:skipped'))
  const promise = root.serial(event, { tag: 'serial-input' })
  const immediate = [...trace]
  let caught
  try {
    await promise
  } catch (error) {
    caught = error
    trace.push('caught')
  }
  await root.fiber.dispose()
  return {
    promiseIdentity: promise instanceof Promise,
    immediate,
    trace,
    sameIdentity: caught === failure,
    error: errorRecord(caught),
  }
}

async function runBail() {
  const root = new Context()
  const trace = []
  const failure = new ReferenceError('bail synchronous failure')
  root.on(bailEvent, () => {
    trace.push('first:throw')
    throw failure
  })
  root.on(bailEvent, () => trace.push('second:skipped'))
  let caught
  try {
    root.bail(bailEvent, { tag: 'bail-input' })
  } catch (error) {
    caught = error
    trace.push('caught')
  }
  await root.fiber.dispose()
  return {
    trace,
    sameIdentity: caught === failure,
    error: errorRecord(caught),
  }
}

async function runWaterfallSync() {
  const root = new Context()
  const trace = []
  const failure = new EvalError('waterfall synchronous failure')
  let innerIdentity = false
  root.on(waterfallEvent, (_value, next) => {
    trace.push('outer:start')
    try {
      return next()
    } catch (error) {
      innerIdentity = error === failure
      trace.push('outer:caught')
      throw error
    }
  })
  root.on(waterfallEvent, () => {
    trace.push('inner:throw')
    throw failure
  })
  let caught
  try {
    root.waterfall(waterfallEvent, { tag: 'waterfall-sync-input' }, () => {
      trace.push('tail:skipped')
    })
  } catch (error) {
    caught = error
    trace.push('caught')
  }
  await root.fiber.dispose()
  return {
    trace,
    innerIdentity,
    sameIdentity: caught === failure,
    error: errorRecord(caught),
  }
}

async function runWaterfallAsync() {
  const root = new Context()
  const trace = []
  const failure = new AggregateError(
    [new TypeError('waterfall cause one'), new RangeError('waterfall cause two')],
    'waterfall asynchronous failure',
  )
  root.on(waterfallEvent, async () => {
    trace.push('listener:start')
    await Promise.resolve()
    trace.push('listener:reject')
    throw failure
  })
  const promise = root.waterfall(
    waterfallEvent,
    { tag: 'waterfall-async-input' },
    () => trace.push('tail:skipped'),
  )
  const immediate = [...trace]
  let caught
  try {
    await promise
  } catch (error) {
    caught = error
    trace.push('caught')
  }
  await root.fiber.dispose()
  return {
    promiseIdentity: promise instanceof Promise,
    immediate,
    trace,
    sameIdentity: caught === failure,
    aggregateIdentity: caught instanceof AggregateError,
    error: errorRecord(caught),
    errors: caught.errors.map(errorRecord),
  }
}

export async function run() {
  return {
    emit: await runEmit(),
    parallel: await runParallel(),
    serial: await runSerial(),
    bail: await runBail(),
    waterfallSync: await runWaterfallSync(),
    waterfallAsync: await runWaterfallAsync(),
  }
}

export async function runFailure() {
  const root = new Context()
  root.on(event, async () => {
    await Promise.resolve()
    throw new TypeError('unhandled event rejection')
  })
  try {
    return await root.parallel(event)
  } finally {
    await root.fiber.dispose()
  }
}
