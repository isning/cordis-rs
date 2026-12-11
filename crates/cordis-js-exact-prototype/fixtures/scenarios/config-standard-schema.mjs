import { Context } from 'cordis'

const init = Symbol.for('cordis.init')
const shapes = ['function', 'constructor', 'object']

function raw(shape, mode, count) {
  return Object.freeze({
    shape,
    mode,
    count,
    token: Object.freeze({ label: `${shape}-${mode}-raw-token` }),
  })
}

export const configs = Object.freeze(Object.fromEntries(shapes.map((shape) => [shape, {
  success: raw(shape, 'success', '7'),
  invalid: raw(shape, 'invalid', 'not-a-number'),
  async: raw(shape, 'async', '11'),
}])))

const defaults = Object.freeze(Object.fromEntries(shapes.map((shape) => [shape, Object.freeze({
  shape,
  mode: 'default',
  count: 5,
  label: `${shape}-default-label`,
  token: Object.freeze({ label: `${shape}-default-token` }),
})])))

const state = Object.fromEntries(shapes.map((shape) => [shape, {
  applyGeneration: 0,
  validationGeneration: 0,
  lastValidated: undefined,
  lastApplied: undefined,
  order: [],
  orderCursor: 0,
  entries: [],
}]))

function validationEntry(shape, generation, kind, input, extra = {}) {
  const current = state[shape]
  current.entries.push({
    kind,
    shape,
    generation,
    inputIdentity: input === undefined
      ? 'undefined'
      : Object.entries(configs[shape]).find(([, value]) => value === input)?.[0] ?? 'unknown',
    ...extra,
  })
}

function createStandardSchema(shape) {
  const standard = {
    version: 1,
    vendor: 'cordis-rs-fixture',
    validate(...args) {
      const [input] = args
      const current = state[shape]
      const generation = ++current.validationGeneration
      current.order.push(`${shape}:validate:${generation}:start`)
      const call = {
        argumentCount: args.length,
        receiverIdentity: this === standard,
      }

      if (input?.mode === 'async') {
        current.order.push(`${shape}:validate:${generation}:async`)
        validationEntry(shape, generation, 'validation-async', input, { call })
        return Promise.resolve({ value: input })
      }

      if (input?.mode === 'invalid') {
        const issues = [
          { message: 'Expected a finite count', path: ['options', { key: 'count' }] },
          { message: 'Invalid fixture config' },
        ]
        current.order.push(`${shape}:validate:${generation}:refused`)
        validationEntry(shape, generation, 'validation-refused', input, { call, issues })
        return { issues }
      }

      const output = input === undefined
        ? defaults[shape]
        : Object.freeze({
            shape,
            mode: input.mode,
            count: Number(input.count),
            label: `${shape}-transformed-label`,
            token: input.token,
          })
      current.lastValidated = output
      current.order.push(`${shape}:validate:${generation}:accepted`)
      validationEntry(shape, generation, 'validation-accepted', input, {
        call,
        output: {
          isDefault: output === defaults[shape],
          transformedCount: output.count,
          transformedLabel: output.label,
          tokenIdentity: input === undefined
            ? output.token === defaults[shape].token
            : output.token === input.token,
          freshFromPreviousApply: output !== current.lastApplied,
        },
      })
      return { value: output }
    },
  }
  return Object.freeze({ '~standard': Object.freeze(standard) })
}

function observe(shape, ctx, config, args) {
  const current = state[shape]
  const previous = current.lastApplied
  current.lastApplied = config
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
    configIsValidatedValue: config === current.lastValidated,
    configChangedSincePreviousApply: previous === undefined || config !== previous,
    configMode: config.mode,
    transformedCount: config.count,
    transformedLabel: config.label,
    tokenIdentity: config.mode === 'default'
      ? config.token === defaults[shape].token
      : config.token === configs[shape].success.token,
  }
}

function effect(shape, generation, observations) {
  const current = state[shape]
  current.order.push(`${shape}:apply:${generation}:accepted`)
  current.entries.push({
    kind: 'apply',
    shape,
    generation,
    observations,
  })
  return async function configCleanup(...args) {
    current.order.push(`${shape}:cleanup:${generation}:start`)
    await Promise.resolve()
    current.order.push(`${shape}:cleanup:${generation}:settled`)
    current.entries.push({
      kind: 'dispose',
      shape,
      generation,
      call: {
        argumentCount: args.length,
        receiverUndefined: this === undefined,
        newTargetUndefined: new.target === undefined,
      },
    })
  }
}

const functionPlugin = {
  functionPlugin(...args) {
    const [ctx, config] = args
    const current = state.function
    const generation = ++current.applyGeneration
    current.order.push(`function:apply:${generation}:start`)
    return effect('function', generation, {
      ...observe('function', ctx, config, args),
      receiverUndefined: this === undefined,
      newTargetUndefined: new.target === undefined,
    })
  },
}.functionPlugin
functionPlugin.Config = createStandardSchema('function')

class ConstructorPlugin {
  static Config = createStandardSchema('constructor')

  constructor(...args) {
    const [ctx, config] = args
    const current = state.constructor
    const generation = ++current.applyGeneration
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
  Config: createStandardSchema('object'),
  apply(...args) {
    const [ctx, config] = args
    const current = state.object
    const generation = ++current.applyGeneration
    current.order.push(`object:apply:${generation}:start`)
    return effect('object', generation, {
      ...observe('object', ctx, config, args),
      receiverUndefined: this === undefined,
      receiverIsComponent: this === objectPlugin,
      newTargetUndefined: new.target === undefined,
    })
  },
}

export const components = Object.freeze({
  function: functionPlugin,
  constructor: ConstructorPlugin,
  object: objectPlugin,
})

export function takeTrace(shape) {
  const current = state[shape]
  const order = current.order.slice(current.orderCursor)
  current.orderCursor = current.order.length
  return {
    shape,
    entries: current.entries.splice(0),
    order,
  }
}

export function describeError(error, ValidationError) {
  return {
    name: error?.name,
    message: error?.message,
    prototypeIdentity: Object.getPrototypeOf(error) === ValidationError.prototype,
    constructorIdentity: error?.constructor === ValidationError,
    validationErrorIdentity: error instanceof ValidationError,
    typeErrorIdentity: error instanceof TypeError,
    recognized: ValidationError.is(error),
    issues: error?.issues,
    descriptors: {
      nameEnumerable: Object.getOwnPropertyDescriptor(error, 'name')?.enumerable,
      messageEnumerable: Object.getOwnPropertyDescriptor(error, 'message')?.enumerable,
      issuesEnumerable: Object.getOwnPropertyDescriptor(error, 'issues')?.enumerable,
    },
  }
}
