import { Context, symbols } from 'cordis'

export const requiredName = 'fixture.required-service'
export const optionalName = 'fixture.optional-service'
export const sourceName = 'fixture.mixin-source'

export const requiredConfig = Object.freeze({
  mode: 'required',
  marker: Symbol('required-config'),
})

export const sourceConfig = Object.freeze({
  mode: 'mixin',
  marker: Symbol('source-config'),
})

const state = {
  order: [],
  checkpoints: [],
  providerGeneration: 0,
  optionalGeneration: 0,
  consumerGeneration: 0,
  arrayConsumerGeneration: 0,
  mixinGeneration: 0,
  manualMixinGeneration: 0,
  values: undefined,
}

function describeError(error) {
  return {
    name: error.name,
    message: error.message,
    errorPrototype: Object.getPrototypeOf(error) === Error.prototype,
    typeErrorPrototype: Object.getPrototypeOf(error) === TypeError.prototype,
  }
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

export const mixinPlugin = (ctx, config = {}) => {
  const generation = ++state.mixinGeneration
  state.order.push(`mixin.${generation}:apply:start`)
  const registration = ctx.mixin(sourceName, {
    echo: 'mixedEcho',
    marker: 'mixedMarker',
    writable: 'mixedWritable',
  })
  if (config.fail) {
    state.order.push(`mixin.${generation}:apply:throw`)
    checkpoint('mixin', 'failure', generation, {
      context: Context.is(ctx),
      mixinProperties: ['mixedEcho', 'mixedMarker', 'mixedWritable'].map((name) => name in ctx),
    })
    throw new TypeError('controlled mixin activation failure')
  }
  state.order.push(`mixin.${generation}:apply:done`)
  checkpoint('mixin', 'activate', generation, {
    context: Context.is(ctx),
    configuredInject: {
      nullPrototype: Object.getPrototypeOf(ctx.fiber.inject) === null,
      keys: Object.keys(ctx.fiber.inject),
    },
    registration: {
      type: typeof registration,
      thenType: typeof registration.then,
      effectLabel: registration[symbols.effect]?.label,
      effectChildLabels: registration[symbols.effect]?.children.map((child) => child.label),
    },
    mixinProperties: ['mixedEcho', 'mixedMarker', 'mixedWritable'].map((name) => name in ctx),
  })
  return async function mixinCleanup(...args) {
    state.order.push(`mixin.${generation}:cleanup:start`)
    await Promise.resolve()
    state.order.push(`mixin.${generation}:cleanup:done`)
    checkpoint('mixin', 'dispose', generation, {
      argumentCount: args.length,
      receiverUndefined: this === undefined,
    })
  }
}

export const manualMixinPlugin = (ctx) => {
  const generation = ++state.manualMixinGeneration
  state.order.push(`manual-mixin.${generation}:apply:start`)
  const registration = ctx.mixin(sourceName, {
    echo: 'mixedEcho',
    marker: 'mixedMarker',
    writable: 'mixedWritable',
  })
  const before = ['mixedEcho', 'mixedMarker', 'mixedWritable'].map((name) => name in ctx)
  const firstResult = registration()
  const afterFirst = ['mixedEcho', 'mixedMarker', 'mixedWritable'].map((name) => name in ctx)
  const secondResult = registration()
  const afterSecond = ['mixedEcho', 'mixedMarker', 'mixedWritable'].map((name) => name in ctx)
  state.order.push(`manual-mixin.${generation}:apply:done`)
  checkpoint('manual-mixin', 'activate', generation, {
    before,
    afterFirst,
    afterSecond,
    firstUndefined: firstResult === undefined,
    secondUndefined: secondResult === undefined,
  })
  return async function manualMixinCleanup(...args) {
    state.order.push(`manual-mixin.${generation}:cleanup:start`)
    await Promise.resolve()
    state.order.push(`manual-mixin.${generation}:cleanup:done`)
    checkpoint('manual-mixin', 'dispose', generation, {
      argumentCount: args.length,
      receiverUndefined: this === undefined,
    })
  }
}

export const partialConflictMixinPlugin = (ctx) => {
  ctx.mixin(sourceName, {
    marker: 'temporaryMixin',
    echo: 'mixedEcho',
  })
}

export const provider = (ctx) => {
  const generation = ++state.providerGeneration
  state.order.push(`provider.${generation}:apply:start`)
  const required = Object.freeze({
    generation,
    marker: Symbol(`required.${generation}`),
  })
  const sourceMarker = Symbol(`source.${generation}`)
  const source = {
    generation,
    marker: sourceMarker,
    writable: `initial.${generation}`,
    echo(...args) {
      return { receiver: this, args, marker: sourceMarker }
    },
  }
  state.values = { required, source, sourceMarker }
  ctx.provide(requiredName, required)
  ctx.provide(sourceName, source)
  state.order.push(`provider.${generation}:provide`)
  checkpoint('provider', 'activate', generation, {
    context: Context.is(ctx),
    requiredIdentity: ctx[requiredName] === required,
    sourceIdentity: ctx[sourceName] === source,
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

provider.provide = [requiredName, sourceName]

export const optionalProvider = (ctx) => {
  const generation = ++state.optionalGeneration
  state.order.push(`optional.${generation}:apply:start`)
  const optional = Object.freeze({
    generation,
    marker: Symbol(`optional.${generation}`),
  })
  state.values.optional = optional
  ctx.provide(optionalName, optional)
  state.order.push(`optional.${generation}:provide`)
  checkpoint('optional', 'activate', generation, {
    context: Context.is(ctx),
    identity: ctx[optionalName] === optional,
  })
  return async function optionalCleanup(...args) {
    state.order.push(`optional.${generation}:cleanup:start`)
    await Promise.resolve()
    state.order.push(`optional.${generation}:cleanup:done`)
    checkpoint('optional', 'dispose', generation, {
      argumentCount: args.length,
      receiverUndefined: this === undefined,
    })
  }
}

optionalProvider.provide = [optionalName]

export const consumer = (ctx) => {
  const generation = ++state.consumerGeneration
  state.order.push(`consumer.${generation}:apply:start`)
  const { required, source, sourceMarker, optional } = state.values
  try {
    const optionalValue = ctx.get(optionalName)
    const firstMethod = ctx.mixedEcho
    const secondMethod = ctx.mixedEcho
    const call = firstMethod('consumer', generation)
    const marker = ctx.mixedMarker
    const assigned = `assigned.${generation}`
    ctx.mixedWritable = assigned
    const inject = ctx.fiber.inject
    const observations = {
      context: Context.is(ctx),
      configuredInject: {
        nullPrototype: Object.getPrototypeOf(inject) === null,
        keys: Object.keys(inject),
        requiredIdentity: inject[requiredName] === requiredConfig,
        sourceIdentity: inject[sourceName] === sourceConfig,
        optionalDeclared: Object.hasOwn(inject, optionalName),
      },
      required: {
        identity: ctx[requiredName] === required,
        accessorIdentity: ctx.get(requiredName) === required,
        markerIdentity: ctx[requiredName].marker === required.marker,
      },
      optional: {
        present: optionalValue !== undefined,
        identity: optionalValue === optional,
        repeatedAccessorIdentity: ctx.get(optionalName) === optionalValue,
      },
      mixin: {
        methodType: typeof firstMethod,
        freshBoundIdentity: firstMethod !== secondMethod,
        receiverIdentity: call.receiver === source,
        args: call.args,
        markerIdentity: marker === sourceMarker && call.marker === sourceMarker,
        assignedValue: source.writable,
        assignedIdentity: source.writable === assigned,
        inOperator: ['mixedEcho', 'mixedMarker', 'mixedWritable'].map((name) => name in ctx),
        temporaryAbsent: !('temporaryMixin' in ctx),
      },
    }
    state.order.push(`consumer.${generation}:apply:done`)
    checkpoint('consumer', 'activate', generation, observations)
  } catch (error) {
    state.order.push(`consumer.${generation}:apply:throw`)
    checkpoint('consumer', 'failure', generation, {
      configuredIdentity: ctx.fiber.inject[requiredName] === requiredConfig,
    }, describeError(error))
    throw error
  }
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

const consumerInjectBase = {
  [requiredName]: requiredConfig,
  [symbols.checkProto]: true,
}

consumer.inject = Object.assign(Object.create(consumerInjectBase), {
  [sourceName]: sourceConfig,
})

export const arrayConsumer = (ctx) => {
  const generation = ++state.arrayConsumerGeneration
  state.order.push(`array-consumer.${generation}:apply:start`)
  const { required, source } = state.values
  const inject = ctx.fiber.inject
  state.order.push(`array-consumer.${generation}:apply:done`)
  checkpoint('array-consumer', 'activate', generation, {
    context: Context.is(ctx),
    configuredInject: {
      nullPrototype: Object.getPrototypeOf(inject) === null,
      keys: Object.keys(inject),
      requiredNull: inject[requiredName] === null,
      sourceNull: inject[sourceName] === null,
      optionalDeclared: Object.hasOwn(inject, optionalName),
    },
    requiredIdentity: ctx[requiredName] === required,
    sourceIdentity: ctx[sourceName] === source,
  })
  return async function arrayConsumerCleanup(...args) {
    state.order.push(`array-consumer.${generation}:cleanup:start`)
    await Promise.resolve()
    state.order.push(`array-consumer.${generation}:cleanup:done`)
    checkpoint('array-consumer', 'dispose', generation, {
      argumentCount: args.length,
      receiverUndefined: this === undefined,
    })
  }
}

arrayConsumer.inject = [requiredName, sourceName]

export function takeCheckpoint() {
  return state.checkpoints.shift()
}

export function remainingCheckpoints() {
  return [...state.checkpoints]
}
