import { Context } from 'cordis'

export const serviceName = 'fixture.shared-object'

const state = {
  order: [],
  checkpoints: [],
  providerGeneration: 0,
  consumerGeneration: 0,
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
  const value = Object.freeze({
    generation,
    marker: Symbol(`provider.${generation}`),
    invoke() {
      return this
    },
  })
  state.currentValue = value
  ctx.provide(serviceName, value)
  state.order.push(`provider.${generation}:provide`)
  checkpoint('provider', 'activate', generation, {
    context: Context.is(ctx),
    directIdentity: ctx[serviceName] === value,
    accessorIdentity: ctx.get(serviceName, false) === value,
    callableReceiverIdentity: ctx[serviceName].invoke() === value,
    frozen: Object.isFrozen(value),
  })
  return async function providerCleanup(...args) {
    state.order.push(`provider.${generation}:cleanup:start`)
    await Promise.resolve()
    state.order.push(`provider.${generation}:cleanup:done`)
    checkpoint('provider', 'dispose', generation, {
      argumentCount: args.length,
      receiverUndefined: this === undefined,
    })
  }
}

provider.provide = [serviceName]

export const consumer = (ctx, config = {}) => {
  const generation = ++state.consumerGeneration
  state.order.push(`consumer.${generation}:apply:start`)
  const value = ctx[serviceName]
  const observations = {
    context: Context.is(ctx),
    strictIdentity: value === state.currentValue,
    accessorIdentity: ctx.get(serviceName) === state.currentValue,
    repeatedReadIdentity: ctx[serviceName] === value,
    inOperator: serviceName in ctx,
    callableReceiverIdentity: value.invoke() === value,
    providerGeneration: value.generation,
  }
  if (config.fail) {
    state.order.push(`consumer.${generation}:apply:throw`)
    const error = new TypeError('controlled service identity consumer failure')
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
