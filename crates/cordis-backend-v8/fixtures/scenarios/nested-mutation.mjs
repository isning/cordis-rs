import { Context } from 'cordis'

const emitEvent = 't043/mutation-emit'
const parallelEvent = 't043/mutation-parallel'
const queryEvent = 't043/mutation-query'
const waterfallEvent = 't043/mutation-waterfall'

function errorRecord(error) {
  return {
    name: error.name,
    message: error.message,
    errorPrototype: Object.getPrototypeOf(error) === error.constructor.prototype,
  }
}

async function runEmit() {
  const root = new Context()
  const receiver = { tag: 'emit-receiver' }
  const outerValue = { tag: 'emit-outer' }
  const nestedValue = { tag: 'emit-nested' }
  const trace = []
  const identities = []
  const receivers = []
  let disposeFirst
  let disposeSelf
  let disposeVictim
  let disposeOnce

  disposeFirst = root.on(emitEvent, function (input) {
    trace.push('first:outer')
    identities.push(input === outerValue)
    receivers.push(this === receiver)
    root.on(emitEvent, function (value) {
      trace.push(`added:${value === nestedValue ? 'nested' : 'later'}`)
      identities.push(value === nestedValue || value === outerValue)
      receivers.push(this === receiver)
    })
    root.on(emitEvent, function (value) {
      trace.push(`prepended:${value === nestedValue ? 'nested' : 'later'}`)
      identities.push(value === nestedValue || value === outerValue)
      receivers.push(this === receiver)
    }, { prepend: true })
    trace.push(`remove:first:${disposeFirst() === undefined}`)
    trace.push(`remove:victim:${disposeVictim() === undefined}`)
    root.emit(receiver, emitEvent, nestedValue)
    trace.push('first:after-nested')
  })
  disposeSelf = root.on(emitEvent, function (input) {
    trace.push(`self:${input === nestedValue ? 'nested' : 'wrong'}`)
    identities.push(input === nestedValue)
    receivers.push(this === receiver)
    trace.push(`remove:self:${disposeSelf() === undefined}`)
  })
  disposeVictim = root.on(emitEvent, () => trace.push('victim:wrong'))
  disposeOnce = root.once(emitEvent, function (input) {
    trace.push(`once:${input === nestedValue ? 'nested' : 'wrong'}`)
    identities.push(input === nestedValue)
    receivers.push(this === receiver)
    trace.push(`remove:once-after-claim:${disposeOnce() === undefined}`)
  })
  root.on(emitEvent, function (input) {
    trace.push(`last:${input === outerValue ? 'outer' : input === nestedValue ? 'nested' : 'wrong'}`)
    identities.push(input === outerValue || input === nestedValue)
    receivers.push(this === receiver)
  })

  const outerReturn = root.emit(receiver, emitEvent, outerValue)
  const afterOuter = [...trace]
  const laterReturn = root.emit(receiver, emitEvent, outerValue)
  const afterLater = [...trace]
  const onceDisposerAfterClaim = disposeOnce()
  await root.fiber.dispose()

  const failureRoot = new Context()
  const failureTrace = []
  let disposeThrower
  let disposeFailureVictim
  disposeThrower = failureRoot.on(emitEvent, () => {
    failureTrace.push('thrower:start')
    disposeFailureVictim()
    failureRoot.on(emitEvent, () => failureTrace.push('added:recovery'))
    throw new TypeError('emit mutation failure')
  })
  disposeFailureVictim = failureRoot.on(emitEvent, () => failureTrace.push('victim:wrong'))
  let failure
  try {
    failureRoot.emit(emitEvent)
  } catch (error) {
    failure = errorRecord(error)
  }
  disposeThrower()
  const recoveryReturn = failureRoot.emit(emitEvent)
  await failureRoot.fiber.dispose()

  return {
    outerReturnUndefined: outerReturn === undefined,
    laterReturnUndefined: laterReturn === undefined,
    onceDisposerAfterClaimUndefined: onceDisposerAfterClaim === undefined,
    afterOuter,
    afterLater,
    identities,
    receivers,
    failure,
    failureTrace,
    recoveryReturnUndefined: recoveryReturn === undefined,
  }
}

async function runParallel() {
  const root = new Context()
  const receiver = { tag: 'parallel-receiver' }
  const outerValue = { tag: 'parallel-outer' }
  const nestedValue = { tag: 'parallel-nested' }
  const trace = []
  const identities = []
  const receivers = []
  let disposeFirst
  let disposeLater

  disposeFirst = root.on(parallelEvent, async function (input) {
    trace.push('first:outer:start')
    identities.push(input === outerValue)
    receivers.push(this === receiver)
    root.on(parallelEvent, function (value) {
      trace.push(`added:${value === nestedValue ? 'nested' : 'later'}`)
      identities.push(value === nestedValue || value === outerValue)
      receivers.push(this === receiver)
    })
    root.on(parallelEvent, function (value) {
      trace.push(`prepended:${value === nestedValue ? 'nested' : 'later'}`)
      identities.push(value === nestedValue || value === outerValue)
      receivers.push(this === receiver)
    }, { prepend: true })
    trace.push(`remove:first:${disposeFirst() === undefined}`)
    const nestedPromise = root.parallel(receiver, parallelEvent, nestedValue)
    trace.push(`first:nested-promise:${nestedPromise instanceof Promise}`)
    await nestedPromise
    trace.push('first:nested:settled')
    trace.push(`remove:started-later:${disposeLater() === undefined}`)
    trace.push('first:outer:finish')
  })
  disposeLater = root.on(parallelEvent, async function (input) {
    trace.push(`later:${input === outerValue ? 'outer' : input === nestedValue ? 'nested' : 'wrong'}:start`)
    identities.push(input === outerValue || input === nestedValue)
    receivers.push(this === receiver)
    await Promise.resolve()
    trace.push(`later:${input === outerValue ? 'outer' : 'nested'}:finish`)
  })
  root.on(parallelEvent, function (input) {
    trace.push(`stable:${input === outerValue ? 'outer' : input === nestedValue ? 'nested' : 'wrong'}`)
    identities.push(input === outerValue || input === nestedValue)
    receivers.push(this === receiver)
  })

  const outerPromise = root.parallel(receiver, parallelEvent, outerValue)
  const immediate = [...trace]
  await outerPromise
  const settled = [...trace]
  const laterPromise = root.parallel(receiver, parallelEvent, outerValue)
  await laterPromise
  const afterLater = [...trace]
  await root.fiber.dispose()

  return {
    outerPromise: outerPromise instanceof Promise,
    laterPromise: laterPromise instanceof Promise,
    immediate,
    settled,
    afterLater,
    identities,
    receivers,
  }
}

async function runQuery() {
  const root = new Context()
  const outerValue = { tag: 'query-outer' }
  const nestedValue = { tag: 'query-nested' }
  const outerAnswer = { tag: 'query-outer-answer' }
  const nestedAnswer = { tag: 'query-nested-answer' }
  const trace = []
  const identities = []
  let nestedPromiseIdentity = false
  let nestedAnswerIdentity = false
  let disposeFirst
  let disposeVictim
  let disposeOnce

  disposeFirst = root.on(queryEvent, async (input) => {
    trace.push('first:outer:start')
    identities.push(input === outerValue)
    root.on(queryEvent, (value) => {
      trace.push(`added:${value === nestedValue ? 'nested' : 'wrong'}`)
      identities.push(value === nestedValue)
      return nestedAnswer
    })
    root.on(queryEvent, (value) => {
      trace.push(`prepended:${value === nestedValue ? 'nested' : 'later'}`)
      identities.push(value === nestedValue || value === outerValue)
    }, { prepend: true })
    trace.push(`remove:first:${disposeFirst() === undefined}`)
    trace.push(`remove:victim:${disposeVictim() === undefined}`)
    const nestedPromise = root.serial(queryEvent, nestedValue)
    nestedPromiseIdentity = nestedPromise instanceof Promise
    const nestedResult = await nestedPromise
    nestedAnswerIdentity = nestedResult === nestedAnswer
    trace.push('first:nested:settled')
    return false
  })
  disposeVictim = root.on(queryEvent, () => {
    trace.push('victim:wrong')
    return 'wrong'
  })
  disposeOnce = root.once(queryEvent, (input) => {
    trace.push(`once:${input === nestedValue ? 'nested' : 'wrong'}`)
    identities.push(input === nestedValue)
    trace.push(`remove:once-after-claim:${disposeOnce() === undefined}`)
    return null
  })
  root.on(queryEvent, (input) => {
    if (input === nestedValue) {
      trace.push('answer:nested:miss')
      identities.push(true)
      return undefined
    }
    trace.push('answer:outer')
    identities.push(input === outerValue)
    return outerAnswer
  })

  const outerPromise = root.serial(queryEvent, outerValue)
  const immediate = [...trace]
  const result = await outerPromise
  const settled = [...trace]
  await root.fiber.dispose()

  return {
    outerPromise: outerPromise instanceof Promise,
    nestedPromise: nestedPromiseIdentity,
    nestedAnswerIdentity,
    outerAnswerIdentity: result === outerAnswer,
    immediate,
    settled,
    identities,
  }
}

async function runWaterfall() {
  const root = new Context()
  const outerValue = { tag: 'waterfall-outer' }
  const nestedValue = { tag: 'waterfall-nested' }
  const outerTail = { tag: 'waterfall-outer-tail' }
  const nestedTail = { tag: 'waterfall-nested-tail' }
  const laterTail = { tag: 'waterfall-later-tail' }
  const trace = []
  const identities = []
  let nestedTailIdentity = false
  let disposeFirst
  let disposeVictim
  let disposeOnce

  disposeFirst = root.on(waterfallEvent, (input, next) => {
    trace.push('first:outer:start')
    identities.push(input === outerValue)
    root.on(waterfallEvent, (value, inner) => {
      trace.push(`added:${value === nestedValue ? 'nested' : 'later'}`)
      identities.push(value === nestedValue || value === outerValue)
      return inner()
    })
    root.on(waterfallEvent, (value, inner) => {
      trace.push(`prepended:${value === nestedValue ? 'nested' : 'later'}`)
      identities.push(value === nestedValue || value === outerValue)
      return inner()
    }, { prepend: true })
    trace.push(`remove:first:${disposeFirst() === undefined}`)
    trace.push(`remove:victim:${disposeVictim() === undefined}`)
    const nestedResult = root.waterfall(waterfallEvent, nestedValue, () => {
      trace.push('tail:nested')
      return nestedTail
    })
    nestedTailIdentity = nestedResult === nestedTail
    trace.push('first:after-nested')
    return next()
  })
  disposeVictim = root.on(waterfallEvent, () => {
    trace.push('victim:wrong')
    return 'wrong'
  })
  disposeOnce = root.once(waterfallEvent, (input, next) => {
    trace.push(`once:${input === nestedValue ? 'nested' : 'wrong'}`)
    identities.push(input === nestedValue)
    trace.push(`remove:once-after-claim:${disposeOnce() === undefined}`)
    return next()
  })
  root.on(waterfallEvent, (input, next) => {
    trace.push(`survivor:${input === outerValue ? 'outer' : input === nestedValue ? 'nested' : 'wrong'}`)
    identities.push(input === outerValue || input === nestedValue)
    return next()
  })

  const outerResult = root.waterfall(waterfallEvent, outerValue, () => {
    trace.push('tail:outer')
    return outerTail
  })
  const afterOuter = [...trace]
  const laterResult = root.waterfall(waterfallEvent, outerValue, () => {
    trace.push('tail:later')
    return laterTail
  })
  const afterLater = [...trace]
  await root.fiber.dispose()

  return {
    nestedTailIdentity,
    outerTailIdentity: outerResult === outerTail,
    laterTailIdentity: laterResult === laterTail,
    afterOuter,
    afterLater,
    identities,
  }
}

export async function run() {
  return {
    emit: await runEmit(),
    parallel: await runParallel(),
    query: await runQuery(),
    waterfall: await runWaterfall(),
  }
}

export async function runFailure() {
  const root = new Context()
  const trace = []
  let disposeVictim
  root.on(emitEvent, () => {
    trace.push('thrower:start')
    disposeVictim()
    root.on(emitEvent, () => trace.push('added:wrong'))
    throw new SyntaxError('nested mutation stopped')
  })
  disposeVictim = root.on(emitEvent, () => trace.push('victim:wrong'))
  try {
    root.emit(emitEvent)
  } catch (error) {
    error.trace = trace
    throw error
  } finally {
    await root.fiber.dispose()
  }
}

export { errorRecord }
