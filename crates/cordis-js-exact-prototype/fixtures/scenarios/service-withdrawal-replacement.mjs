import { Context } from 'cordis'

export const serviceName = 'fixture.withdrawal-replacement'

const state = {
  order: [],
  checkpoints: [],
  providerGeneration: 0,
  consumerGeneration: 0,
  values: [],
  consumerValues: [],
  currentValue: undefined,
}

function checkpoint(role, phase, generation, observations = {}, error) {
  state.checkpoints.push({
    role,
    phase,
    generation,
    observations,
    order: [...state.order],
    ...(error ? { error } : {}),
  })
}

export const provider = (ctx) => {
  const generation = ++state.providerGeneration
  state.order.push(`provider.${generation}:apply:start`)
  const marker = Symbol(`provider.${generation}`)
  const previous = state.currentValue
  const value = Object.freeze({
    generation,
    marker,
    invoke() {
      return this
    },
  })
  state.values.push(value)
  state.currentValue = value
  ctx.provide(serviceName, value)
  state.order.push(`provider.${generation}:provide`)
  checkpoint('provider', 'activate', generation, {
    context: Context.is(ctx),
    identity: ctx[serviceName] === value,
    accessorIdentity: ctx.get(serviceName, false) === value,
    freshFromPrevious: previous === undefined || value !== previous,
    previousStillOld: previous === undefined || previous.generation === generation - 1,
    retainedValueCount: state.values.length,
  })
  return async function providerCleanup(...args) {
    state.order.push(`provider.${generation}:cleanup:start`)
    await Promise.resolve()
    state.order.push(`provider.${generation}:cleanup:done`)
    checkpoint('provider', 'dispose', generation, {
      argumentCount: args.length,
      receiverUndefined: this === undefined,
      retainedIdentity: state.values[generation - 1] === value,
      retainedGeneration: value.generation,
    })
  }
}

provider.provide = [serviceName]

export const consumer = (ctx, config = {}) => {
  const generation = ++state.consumerGeneration
  state.order.push(`consumer.${generation}:apply:start`)
  const previous = state.consumerValues.at(-1)
  const value = ctx[serviceName]
  state.consumerValues.push(value)
  const observations = {
    context: Context.is(ctx),
    identity: value === state.currentValue,
    accessorIdentity: ctx.get(serviceName) === state.currentValue,
    repeatedIdentity: ctx[serviceName] === value,
    providerGeneration: value.generation,
    freshFromPrevious: previous === undefined || value !== previous,
    previousStillOld: previous === undefined || previous.generation === value.generation - 1,
    retainedConsumerValueCount: state.consumerValues.length,
    callableReceiverIdentity: value.invoke() === value,
  }
  if (config.fail) {
    state.order.push(`consumer.${generation}:apply:throw`)
    const error = new TypeError('controlled replacement consumer failure')
    checkpoint('consumer', 'failure', generation, observations, {
      name: error.name,
      message: error.message,
      typeErrorPrototype: Object.getPrototypeOf(error) === TypeError.prototype,
    })
    throw error
  }
  state.order.push(`consumer.${generation}:apply:done`)
  checkpoint('consumer', 'activate', generation, observations)
  return async function consumerCleanup(...args) {
    state.order.push(`consumer.${generation}:cleanup:start`)
    await Promise.resolve()
    state.order.push(`consumer.${generation}:cleanup:done`)
    checkpoint('consumer', 'dispose', generation, {
      argumentCount: args.length,
      receiverUndefined: this === undefined,
      retainedIdentity: state.consumerValues[generation - 1] === value,
      retainedProviderGeneration: value.generation,
    })
  }
}

consumer.inject = [serviceName]

export function takeCheckpoint() {
  return state.checkpoints.shift()
}

export function remainingCheckpoints() {
  return [...state.checkpoints]
}
