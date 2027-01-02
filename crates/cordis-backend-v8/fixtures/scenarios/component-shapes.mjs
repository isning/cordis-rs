import { Context } from 'cordis'

const init = Symbol.for('cordis.init')
const shapes = ['function', 'constructor', 'object']

function config(shape, mode) {
  return Object.freeze({
    shape,
    mode,
    token: Object.freeze({ label: `${shape}-${mode}-config-token` }),
  })
}

export const successConfigs = Object.freeze(Object.fromEntries(
  shapes.map((shape) => [shape, config(shape, 'success')]),
))

export const failureConfigs = Object.freeze(Object.fromEntries(
  shapes.map((shape) => [shape, config(shape, 'failure')]),
))

const state = Object.fromEntries(shapes.map((shape) => [shape, {
  generation: 0,
  order: [],
  checkpoints: [],
}]))

function checkpoint(shape, kind, generation, observations, extra = {}) {
  const current = state[shape]
  current.checkpoints.push({
    kind,
    shape,
    generation,
    observations,
    order: [...current.order],
    ...extra,
  })
}

function observe(shape, ctx, config, args) {
  return {
    argumentCount: args.length,
    contextIdentity: Context.is(ctx),
    rootIdentity:
      Context.is(ctx[Context.root]) &&
      ctx[Context.root] !== ctx &&
      ctx[Context.root][Context.root] === ctx[Context.root],
    fiberContextIdentity: ctx.fiber.ctx === ctx,
    fiberName: ctx.fiber.name,
    fiberState: ctx.fiber.state,
    configIdentity: config === (config.mode === 'success'
      ? successConfigs[shape]
      : failureConfigs[shape]),
    configTokenIdentity: config.token === (config.mode === 'success'
      ? successConfigs[shape].token
      : failureConfigs[shape].token),
    configMode: config.mode,
  }
}

function effect(shape, generation, observations) {
  const current = state[shape]
  if (observations.configMode === 'failure') {
    return Promise.resolve().then(() => {
      current.order.push(`${shape}:apply:${generation}:reject`)
      checkpoint(shape, 'failure', generation, observations)
      throw new TypeError(`controlled ${shape} plugin failure`)
    })
  }

  const cleanup = async function componentCleanup(...cleanupArgs) {
    const cleanupCall = {
      argumentCount: cleanupArgs.length,
      receiverUndefined: this === undefined,
      newTargetUndefined: new.target === undefined,
    }
    current.order.push(`${shape}:cleanup:${generation}:start`)
    await Promise.resolve()
    current.order.push(`${shape}:cleanup:${generation}:settled`)
    checkpoint(shape, 'dispose', generation, observations, { cleanup: cleanupCall })
  }
  if (generation === 1) {
    current.order.push(`${shape}:apply:${generation}:sync`)
    checkpoint(shape, 'activate', generation, observations)
    return cleanup
  }
  current.order.push(`${shape}:apply:${generation}:pending`)
  return Promise.resolve().then(() => {
    current.order.push(`${shape}:apply:${generation}:settled`)
    checkpoint(shape, 'activate', generation, observations)
    return cleanup
  })
}

const functionPlugin = {
  functionPlugin(...args) {
    const [ctx, config] = args
    const current = state.function
    const generation = ++current.generation
    const observations = {
      ...observe('function', ctx, config, args),
      receiverUndefined: this === undefined,
      newTargetUndefined: new.target === undefined,
    }
    current.order.push(`function:apply:${generation}:start`)
    return effect('function', generation, observations)
  },
}.functionPlugin

class ConstructorPlugin {
  constructor(...args) {
    const [ctx, config] = args
    const current = state.constructor
    const generation = ++current.generation
    const allocated = this
    const observations = {
      ...observe('constructor', ctx, config, args),
      receiverIsAllocatedInstance: this instanceof ConstructorPlugin,
      newTargetIdentity: new.target === ConstructorPlugin,
    }
    current.order.push(`constructor:construct:${generation}:start`)
    const result = {
      [init](...initArgs) {
        observations.constructorResult = {
          replacedAllocatedInstance: result !== allocated,
          receiverIdentity: this === result,
          argumentCount: initArgs.length,
          newTargetUndefined: new.target === undefined,
        }
        current.order.push(`constructor:init:${generation}:start`)
        return effect('constructor', generation, observations)
      },
    }
    return result
  }
}

const objectPlugin = {
  name: 'objectPlugin',
  apply(...args) {
    const [ctx, config] = args
    const current = state.object
    const generation = ++current.generation
    const observations = {
      ...observe('object', ctx, config, args),
      receiverUndefined: this === undefined,
      receiverIsComponent: this === objectPlugin,
      newTargetUndefined: new.target === undefined,
    }
    current.order.push(`object:apply:${generation}:start`)
    return effect('object', generation, observations)
  },
}

export const components = Object.freeze({
  function: functionPlugin,
  constructor: ConstructorPlugin,
  object: objectPlugin,
})

export function takeCheckpoint(shape) {
  return state[shape].checkpoints.shift()
}

export function allCheckpoints() {
  return Object.fromEntries(shapes.map((shape) => [shape, [...state[shape].checkpoints]]))
}
