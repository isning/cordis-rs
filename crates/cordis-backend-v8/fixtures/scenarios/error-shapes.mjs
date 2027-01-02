import { Context, ValidationError, resolveConfig } from 'cordis'

// The fixed bridge intentionally exposes the same public event used by the
// unchanged T040 Event oracle; T052 varies only the listener failures.
const event = 't040/event-modes'

function keyName(key) {
  return typeof key === 'symbol' ? `symbol:${key.description ?? ''}` : key
}

function descriptor(error, key) {
  let owner = error
  let depth = 0
  while (owner && !Object.prototype.hasOwnProperty.call(owner, key)) {
    owner = Object.getPrototypeOf(owner)
    depth += 1
  }
  if (!owner) return null
  const value = Object.getOwnPropertyDescriptor(owner, key)
  return {
    owner: depth === 0 ? 'own' : `prototype:${depth}`,
    enumerable: value.enumerable,
    configurable: value.configurable,
    writable: 'writable' in value ? value.writable : null,
    getter: typeof value.get === 'function',
    setter: typeof value.set === 'function',
  }
}

export function describeError(error) {
  return {
    name: error.name,
    message: error.message,
    constructorName: error.constructor.name,
    prototypeIsConstructorPrototype: Object.getPrototypeOf(error) === error.constructor.prototype,
    instanceof: {
      error: error instanceof Error,
      typeError: error instanceof TypeError,
      aggregateError: error instanceof AggregateError,
      validationError: error instanceof ValidationError,
    },
    ownKeys: Reflect.ownKeys(error).map(keyName),
    enumerableKeys: Object.keys(error),
    descriptors: Object.fromEntries(
      ['name', 'message', 'stack', 'cause', 'errors', 'issues']
        .map((key) => [key, descriptor(error, key)]),
    ),
  }
}

function captureSync(callback) {
  let completed = false
  let caught
  try {
    callback()
    completed = true
  } catch (error) {
    caught = error
  }
  return { completed, caught }
}

async function captureAsync(callback) {
  let synchronous
  let task
  try {
    task = callback()
  } catch (error) {
    synchronous = error
  }
  let rejected
  if (!synchronous) {
    try {
      await task
    } catch (error) {
      rejected = error
    }
  }
  return {
    synchronous,
    rejected,
    returnedPromise: task instanceof Promise,
  }
}

function invalidSchema() {
  return {
    Config: {
      '~standard': {
        version: 1,
        vendor: 'cordis-rs-error-fixture',
        validate() {
          return {
            issues: [
              { message: 'Expected a value', path: ['options', { key: 'value' }] },
              { message: 'Invalid fixture config' },
            ],
          }
        },
      },
    },
  }
}

function asyncSchema() {
  return {
    Config: {
      '~standard': {
        version: 1,
        vendor: 'cordis-rs-error-fixture',
        validate(value) {
          return Promise.resolve({ value })
        },
      },
    },
  }
}

export async function run(root = new Context()) {
  const eventRoot = new Context()
  const ordinaryCause = Object.freeze({ tag: 'ordinary-cause' })
  const ordinary = new Error('ordinary failure', { cause: ordinaryCause })

  const emitCause = Object.freeze({ tag: 'emit-cause' })
  const emitFailure = new Error('event synchronous failure', { cause: emitCause })
  const removeEmit = eventRoot.on(event, () => {
    throw emitFailure
  })
  const emit = captureSync(() => eventRoot.emit(event, { tag: 'emit-input' }))
  removeEmit()

  const serialCause = Object.freeze({ tag: 'serial-cause' })
  const serialFailure = new RangeError('event asynchronous failure', { cause: serialCause })
  const removeSerial = eventRoot.on(event, async () => {
    await Promise.resolve()
    throw serialFailure
  })
  const serial = await captureAsync(() => eventRoot.serial(event, { tag: 'serial-input' }))
  removeSerial()

  const parallelFirst = new TypeError('parallel first')
  const parallelSecond = new URIError('parallel second')
  const removeParallelFirst = eventRoot.on(event, () => {
    throw parallelFirst
  })
  const removeParallelSecond = eventRoot.on(event, async () => {
    await Promise.resolve()
    throw parallelSecond
  })
  const parallel = await captureAsync(() => eventRoot.parallel(event, { tag: 'parallel-input' }))
  removeParallelFirst()
  removeParallelSecond()

  const validation = captureSync(() => resolveConfig(invalidSchema(), { value: null }))
  const asyncValidation = captureSync(() => resolveConfig(asyncSchema(), { value: 1 }))

  const cleanupCause = Object.freeze({ tag: 'cleanup-cause' })
  const cleanupFailure = new Error('cleanup rejection', { cause: cleanupCause })
  let cleanupObserved
  let cleanupCount = 0
  const cleanupPlugin = (ctx) => {
    ctx.effect(() => async function cleanup() {
      cleanupCount += 1
      cleanupObserved = cleanupFailure
      await Promise.resolve()
      throw cleanupFailure
    }, 'error-shape-cleanup')
  }
  const child = root.use(cleanupPlugin)
  await child
  const fiber = Object.getPrototypeOf(child)
  const cleanup = await captureAsync(() => fiber.dispose())

  return {
    ordinary: {
      error: describeError(ordinary),
      causeIdentity: ordinary.cause === ordinaryCause,
    },
    event: {
      emit: {
        synchronousThrow: !emit.completed,
        sameIdentity: emit.caught === emitFailure,
        causeIdentity: emit.caught?.cause === emitCause,
        error: describeError(emit.caught),
      },
      serial: {
        synchronousThrow: !!serial.synchronous,
        returnedPromise: serial.returnedPromise,
        sameIdentity: serial.rejected === serialFailure,
        causeIdentity: serial.rejected?.cause === serialCause,
        error: describeError(serial.rejected),
      },
      parallel: {
        synchronousThrow: !!parallel.synchronous,
        returnedPromise: parallel.returnedPromise,
        aggregateIdentity: parallel.rejected instanceof AggregateError,
        childOrderIdentity:
          parallel.rejected?.errors?.[0] === parallelFirst &&
          parallel.rejected?.errors?.[1] === parallelSecond,
        error: describeError(parallel.rejected),
        children: parallel.rejected?.errors?.map(describeError),
      },
    },
    config: {
      validation: {
        synchronousThrow: !validation.completed,
        error: describeError(validation.caught),
        issuesIdentity: validation.caught?.issues?.[0]?.message === 'Expected a value',
      },
      async: {
        synchronousThrow: !asyncValidation.completed,
        error: describeError(asyncValidation.caught),
      },
    },
    cleanup: {
      synchronousThrow: !!cleanup.synchronous,
      returnedPromise: cleanup.returnedPromise,
      publicRejection: cleanup.rejected ? describeError(cleanup.rejected) : null,
      contained: !cleanup.synchronous && !cleanup.rejected,
      originalIdentity: cleanupObserved === cleanupFailure,
      causeIdentity: cleanupObserved?.cause === cleanupCause,
      error: describeError(cleanupObserved),
      count: cleanupCount,
      terminal: {
        uid: fiber.uid,
        state: fiber.state,
        registrySize: root.registry.size,
      },
    },
  }
}
