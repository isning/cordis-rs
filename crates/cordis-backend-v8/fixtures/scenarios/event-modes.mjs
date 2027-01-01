import { Context } from 'cordis'

const event = 't040/event-modes'

function errorRecord(error) {
  return {
    name: error.name,
    message: error.message,
    errorPrototype: Object.getPrototypeOf(error) === error.constructor.prototype,
  }
}

export async function run() {
  const root = new Context()

  const emitTrace = []
  const removeEmitFirst = root.on(event, (value) => {
    emitTrace.push(`first:start:${value}`)
    return Promise.resolve().then(() => emitTrace.push(`first:settled:${value}`))
  })
  const removeEmitSecond = root.on(event, (value) => {
    emitTrace.push(`second:${value}`)
  })
  const emitReturn = root.emit(event, 1)
  const emitImmediate = [...emitTrace]
  await Promise.resolve()
  const emitSettled = [...emitTrace]
  removeEmitFirst()
  removeEmitSecond()

  const reentryRoot = new Context()
  const reentryTrace = []
  let nested = false
  reentryRoot.on(event, (value) => {
    reentryTrace.push(`first:${value}`)
    if (!nested) {
      nested = true
      reentryRoot.emit(event, 'nested')
    }
  })
  reentryRoot.on(event, value => reentryTrace.push(`second:${value}`))
  reentryRoot.emit(event, 'outer')
  await reentryRoot.fiber.dispose()

  const parallelTrace = []
  root.on(event, async (value) => {
    parallelTrace.push(`first:start:${value}`)
    await Promise.resolve()
    parallelTrace.push(`first:reject:${value}`)
    throw new TypeError('parallel first')
  })
  root.on(event, (value) => {
    parallelTrace.push(`second:throw:${value}`)
    throw new RangeError('parallel second')
  })
  root.on(event, async (value) => {
    parallelTrace.push(`third:start:${value}`)
    await Promise.resolve()
    parallelTrace.push(`third:finish:${value}`)
  })
  const parallelPromise = root.parallel(event, 2)
  const parallelImmediate = [...parallelTrace]
  let parallelError
  try {
    await parallelPromise
  } catch (error) {
    parallelError = {
      ...errorRecord(error),
      aggregatePrototype: error instanceof AggregateError,
      errors: error.errors.map(errorRecord),
    }
  }
  const parallelSettled = [...parallelTrace]
  await root.fiber.dispose()

  const serialRoot = new Context()
  const serialTrace = []
  serialRoot.on(event, async (value) => {
    serialTrace.push(`first:start:${value}`)
    await Promise.resolve()
    serialTrace.push(`first:false:${value}`)
    return false
  })
  serialRoot.on(event, (value) => {
    serialTrace.push(`second:zero:${value}`)
    return 0
  })
  serialRoot.on(event, (value) => {
    serialTrace.push(`third:skipped:${value}`)
    return 'wrong'
  })
  const serialPromise = serialRoot.serial(event, 3)
  const serialImmediate = [...serialTrace]
  const serialResult = await serialPromise
  const serialSettled = [...serialTrace]
  await serialRoot.fiber.dispose()

  const failureRoot = new Context()
  const emitFailureTrace = []
  failureRoot.on(event, () => {
    emitFailureTrace.push('throw')
    throw new SyntaxError('emit stopped')
  })
  failureRoot.on(event, () => emitFailureTrace.push('skipped'))
  let emitError
  try {
    failureRoot.emit(event, 4)
  } catch (error) {
    emitError = errorRecord(error)
  }
  await failureRoot.fiber.dispose()

  const rejectionRoot = new Context()
  const serialFailureTrace = []
  rejectionRoot.on(event, async () => {
    serialFailureTrace.push('reject')
    throw new URIError('serial stopped')
  })
  rejectionRoot.on(event, () => serialFailureTrace.push('skipped'))
  let serialError
  try {
    await rejectionRoot.serial(event, 5)
  } catch (error) {
    serialError = errorRecord(error)
  }
  await rejectionRoot.fiber.dispose()

  const emptyRoot = new Context()
  const emptyEmit = emptyRoot.emit(event, 6)
  const emptyParallel = emptyRoot.parallel(event, 7)
  const emptySerial = emptyRoot.serial(event, 8)
  const empty = {
    emitUndefined: emptyEmit === undefined,
    parallelPromise: emptyParallel instanceof Promise,
    serialPromise: emptySerial instanceof Promise,
    parallelResultUndefined: (await emptyParallel) === undefined,
    serialResultUndefined: (await emptySerial) === undefined,
  }
  await emptyRoot.fiber.dispose()

  return {
    emit: {
      returnUndefined: emitReturn === undefined,
      immediate: emitImmediate,
      settled: emitSettled,
      error: emitError,
      failureTrace: emitFailureTrace,
      reentry: reentryTrace,
    },
    parallel: {
      returnPromise: parallelPromise instanceof Promise,
      immediate: parallelImmediate,
      settled: parallelSettled,
      error: parallelError,
    },
    serial: {
      returnPromise: serialPromise instanceof Promise,
      immediate: serialImmediate,
      settled: serialSettled,
      result: serialResult,
      error: serialError,
      failureTrace: serialFailureTrace,
    },
    empty,
  }
}
