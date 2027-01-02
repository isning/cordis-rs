import { Context } from 'cordis'

export const callableName = 'fixture.callable-service'
export const className = 'fixture.class-service'
export const symbolName = 'fixture.symbol-service'

const state = {
  order: [],
  checkpoints: [],
  providerGeneration: 0,
  consumerGeneration: 0,
  values: undefined,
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
  const callableMarker = Symbol(`callable.${generation}`)
  function callable(...args) {
    return {
      receiver: this,
      args,
      identity: callable,
      marker: callableMarker,
    }
  }
  callable.marker = callableMarker

  const classMarker = Symbol(`class.${generation}`)
  class SharedClass {
    static marker = classMarker

    constructor(value) {
      this.value = value
    }

    invoke() {
      return this
    }
  }

  const sharedSymbol = Symbol(`shared.${generation}`)
  state.values = { callable, SharedClass, sharedSymbol, callableMarker, classMarker }
  ctx.provide(callableName, callable)
  ctx.provide(className, SharedClass)
  ctx.provide(symbolName, sharedSymbol)
  state.order.push(`provider.${generation}:provide`)

  const receiver = { role: 'provider' }
  const call = ctx[callableName].call(receiver, 'provider', generation)
  const instance = new ctx[className]('provider')
  checkpoint('provider', 'activate', generation, {
    context: Context.is(ctx),
    callable: {
      identity: ctx[callableName] === callable,
      accessorIdentity: ctx.get(callableName, false) === callable,
      type: typeof ctx[callableName],
      functionPrototype: Object.getPrototypeOf(ctx[callableName]) === Function.prototype,
      ownPrototype: ctx[callableName].prototype === callable.prototype,
      receiver: call.receiver === receiver,
      args: call.args,
      returnIdentity: call.identity === callable,
      markerIdentity: call.marker === callableMarker,
    },
    class: {
      identity: ctx[className] === SharedClass,
      accessorIdentity: ctx.get(className, false) === SharedClass,
      type: typeof ctx[className],
      functionPrototype: Object.getPrototypeOf(ctx[className]) === Function.prototype,
      prototypeIdentity: ctx[className].prototype === SharedClass.prototype,
      instanceOfService: instance instanceof ctx[className],
      instanceOfOriginal: instance instanceof SharedClass,
      instancePrototype: Object.getPrototypeOf(instance) === SharedClass.prototype,
      constructorIdentity: instance.constructor === SharedClass,
      receiverIdentity: instance.invoke() === instance,
      staticMarkerIdentity: ctx[className].marker === classMarker,
    },
    symbol: {
      identity: ctx[symbolName] === sharedSymbol,
      accessorIdentity: ctx.get(symbolName, false) === sharedSymbol,
      repeatedIdentity: ctx[symbolName] === ctx[symbolName],
      type: typeof ctx[symbolName],
      description: ctx[symbolName].description,
      globalKey: Symbol.keyFor(ctx[symbolName]),
    },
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

provider.provide = [callableName, className, symbolName]

export const consumer = (ctx, config = {}) => {
  const generation = ++state.consumerGeneration
  state.order.push(`consumer.${generation}:apply:start`)
  const { callable, SharedClass, sharedSymbol, callableMarker, classMarker } = state.values
  const callableValue = ctx[callableName]
  const classValue = ctx[className]
  const symbolValue = ctx[symbolName]
  const receiver = { role: 'consumer', generation }
  const call = Reflect.apply(callableValue, receiver, ['consumer', generation])
  const instance = Reflect.construct(classValue, [`consumer.${generation}`])
  const observations = {
    context: Context.is(ctx),
    callable: {
      identity: callableValue === callable,
      accessorIdentity: ctx.get(callableName) === callable,
      repeatedIdentity: ctx[callableName] === callableValue,
      type: typeof callableValue,
      functionPrototype: Object.getPrototypeOf(callableValue) === Function.prototype,
      ownPrototype: callableValue.prototype === callable.prototype,
      receiver: call.receiver === receiver,
      args: call.args,
      returnIdentity: call.identity === callable,
      markerIdentity: call.marker === callableMarker && callableValue.marker === callableMarker,
    },
    class: {
      identity: classValue === SharedClass,
      accessorIdentity: ctx.get(className) === SharedClass,
      repeatedIdentity: ctx[className] === classValue,
      type: typeof classValue,
      functionPrototype: Object.getPrototypeOf(classValue) === Function.prototype,
      prototypeIdentity: classValue.prototype === SharedClass.prototype,
      instanceOfService: instance instanceof classValue,
      instanceOfOriginal: instance instanceof SharedClass,
      instancePrototype: Object.getPrototypeOf(instance) === SharedClass.prototype,
      constructorIdentity: instance.constructor === SharedClass,
      receiverIdentity: instance.invoke() === instance,
      value: instance.value,
      staticMarkerIdentity: classValue.marker === classMarker,
    },
    symbol: {
      identity: symbolValue === sharedSymbol,
      accessorIdentity: ctx.get(symbolName) === sharedSymbol,
      repeatedIdentity: ctx[symbolName] === symbolValue,
      type: typeof symbolValue,
      description: symbolValue.description,
      globalKey: Symbol.keyFor(symbolValue),
    },
    inOperator: [callableName, className, symbolName].map((name) => name in ctx),
  }
  if (config.fail) {
    state.order.push(`consumer.${generation}:apply:throw`)
    const error = new TypeError('controlled service shape consumer failure')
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

consumer.inject = [callableName, className, symbolName]

export function takeCheckpoint() {
  return state.checkpoints.shift()
}

export function remainingCheckpoints() {
  return [...state.checkpoints]
}
