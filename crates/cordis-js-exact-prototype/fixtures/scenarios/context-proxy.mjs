import { Context, symbols } from 'cordis'

const init = Symbol.for('cordis.init')
const shapes = ['function', 'constructor', 'object']
const publicSymbolNames = [
  'shadow',
  'caller',
  'receiver',
  'original',
  'decorator',
  'initHooks',
  'checkProto',
  'root',
  'effect',
  'filter',
  'isolate',
  'intercept',
  'init',
  'check',
  'invoke',
  'metadata',
  'extend',
  'tracker',
  'mergeIntercept',
  'resolveIntercept',
]
let firstRuntimeRoot

function config(shape, mode) {
  return Object.freeze({ shape, mode })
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
  baseline: undefined,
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

function captureError(callback) {
  try {
    callback()
    return null
  } catch (error) {
    return {
      name: error.name,
      message: error.message,
      errorPrototype: Object.getPrototypeOf(error) === Error.prototype,
      typeErrorPrototype: Object.getPrototypeOf(error) === TypeError.prototype,
    }
  }
}

function exercise(shape, ctx, generation) {
  const current = state[shape]
  const prefix = shape
  const objectName = `${prefix}.object`
  const functionName = `${prefix}.function`
  const symbolName = `${prefix}.symbol`
  const undefinedName = `${prefix}.undefined`
  const nullName = `${prefix}.null`
  const falseName = `${prefix}.false`
  const zeroName = `${prefix}.zero`
  const emptyName = `${prefix}.empty`
  const missingName = `${prefix}.missing`

  const firstObject = Object.freeze({ label: `${prefix}:first` })
  const secondObject = Object.freeze({ label: `${prefix}:second` })
  const thirdObject = Object.freeze({ label: `${prefix}:third` })
  const serviceSymbol = Symbol(`${prefix}:service-symbol`)
  const serviceFunction = function serviceFunction() {
    return this
  }

  current.order.push(`${prefix}:provide:start`)
  const provideResults = [
    ctx.provide(objectName, firstObject),
    ctx.provide(functionName, serviceFunction),
    ctx.provide(symbolName, serviceSymbol),
    ctx.provide(undefinedName, undefined),
    ctx.provide(nullName, null),
    ctx.provide(falseName, false),
    ctx.provide(zeroName, 0),
    ctx.provide(emptyName, ''),
  ]
  current.order.push(`${prefix}:provide:done`)

  const getAccessor = ctx.get
  const setAccessor = ctx.set
  const provideAccessor = ctx.provide
  const ignoredReceiver = Object.freeze({ ignored: true })
  const accessorRead = getAccessor.call(ignoredReceiver, objectName, false)
  setAccessor.call(ignoredReceiver, objectName, secondObject)
  const accessorSetRead = ctx[objectName]

  const ownOverlay = ctx.extend({
    [objectName]: undefined,
    ownFalse: false,
    ownZero: 0,
    ownEmpty: '',
  })
  const receiverBase = ctx.extend({
    get inheritedReceiver() {
      return this
    },
    inheritedZero: 0,
  })
  const receiverChild = receiverBase.extend({ ownFalse: false })
  const receiverMarker = Object.freeze({ marker: `${prefix}:receiver` })
  const receiverOverlay = ctx.extend({ [symbols.receiver]: receiverMarker })
  const shadow = ctx.extend({
    [symbols.shadow]: ctx,
    shadowFalse: false,
  })
  const shadowNested = shadow.extend({ nestedZero: 0 })
  const propertySymbol = Symbol(`${prefix}:property-key`)
  const firstPropertySymbol = Symbol(`${prefix}:property-first`)
  const secondPropertySymbol = Symbol(`${prefix}:property-second`)
  const symbolOverlay = ctx.extend({ [propertySymbol]: firstPropertySymbol })
  symbolOverlay[propertySymbol] = secondPropertySymbol

  ctx[objectName] = thirdObject
  ctx._private = 0
  ctx[0] = ''
  const ordinarySymbol = Symbol(`${prefix}:ordinary-key`)
  ctx[ordinarySymbol] = serviceSymbol

  const runtimeRoot = ctx[Context.root]
  const sharedRuntimeRoot = firstRuntimeRoot === undefined || runtimeRoot === firstRuntimeRoot
  firstRuntimeRoot ??= runtimeRoot
  const extended = ctx.extend({})
  const isolated = ctx.isolate(`${prefix}.isolate`)
  const intercepted = ctx.intercept(`${prefix}.intercept`, { generation })
  const isSymbol = Symbol.for('cordis.is')
  const markerPrototype = { [isSymbol]: true }
  const markerChild = Object.create(markerPrototype)
  const markerFalse = { [isSymbol]: false }
  const markerFailure = captureError(() => Context.is(Object.defineProperty({}, isSymbol, {
    get() {
      throw new RangeError('context marker failed')
    },
  })))
  const contextIsDescriptor = Object.getOwnPropertyDescriptor(Context, 'is')
  const markerDescriptor = Object.getOwnPropertyDescriptor(Context.prototype, isSymbol)
  const coercionDescriptor = Object.getOwnPropertyDescriptor(Context.is, Symbol.toPrimitive)
  const symbolDescriptors = Object.fromEntries(publicSymbolNames.map((name) => {
    const descriptor = Object.getOwnPropertyDescriptor(symbols, name)
    return [name, {
      writable: descriptor?.writable,
      enumerable: descriptor?.enumerable,
      configurable: descriptor?.configurable,
    }]
  }))

  const observations = {
    contextIdentity: Context.is(ctx),
    rootIdentity: Context.is(ctx[Context.root]),
    contextStatics: {
      isFunction: typeof Context.is === 'function',
      coercesToGlobalSymbol: Context.is[Symbol.toPrimitive]() === isSymbol,
      contextPrototypeMarked: Context.prototype[Context.is] === true,
      contextPrototypeMarkerOwn: Object.hasOwn(Context.prototype, isSymbol),
      contextPrototypeIsContext: Context.is(Context.prototype),
      derivedAreContexts: [extended, isolated, intercepted].every(Context.is),
      nullRejected: Context.is(null) === false,
      plainRejected: Context.is({}) === false,
      explicitMarkerAccepted: Context.is({ [isSymbol]: true }),
      inheritedMarkerAccepted: Context.is(markerChild),
      falseMarkerRejected: Context.is(markerFalse) === false,
      markerFailure,
      isDescriptor: {
        writable: contextIsDescriptor?.writable,
        enumerable: contextIsDescriptor?.enumerable,
        configurable: contextIsDescriptor?.configurable,
      },
      markerDescriptor: {
        value: markerDescriptor?.value,
        writable: markerDescriptor?.writable,
        enumerable: markerDescriptor?.enumerable,
        configurable: markerDescriptor?.configurable,
      },
      coercionDescriptor: {
        writable: coercionDescriptor?.writable,
        enumerable: coercionDescriptor?.enumerable,
        configurable: coercionDescriptor?.configurable,
      },
    },
    runtimeRoot: {
      sharedAcrossPluginsAndGenerations: sharedRuntimeRoot,
      contextRootIdentity: runtimeRoot === ctx[Context.root],
      rootCycle: runtimeRoot[Context.root] === runtimeRoot,
      contextRootInherited: !Object.hasOwn(ctx, Context.root),
      rootOwnsRoot: Object.hasOwn(runtimeRoot, Context.root),
      rootPrototype: Object.getPrototypeOf(runtimeRoot) === Context.prototype,
      contextPrototype: Object.getPrototypeOf(ctx) === runtimeRoot,
      derivedShareRoot: [extended, isolated, intercepted]
        .every((value) => value[Context.root] === runtimeRoot),
    },
    publicSymbols: {
      keys: Object.keys(symbols),
      ownNames: Object.getOwnPropertyNames(symbols),
      ownSymbolCount: Object.getOwnPropertySymbols(symbols).length,
      identities: Object.fromEntries(publicSymbolNames.map((name) => [
        name,
        symbols[name] === Symbol.for(`cordis.${name}`),
      ])),
      descriptors: symbolDescriptors,
      plainPrototype: Object.getPrototypeOf(symbols) === Object.prototype,
      extensible: Object.isExtensible(symbols),
      sealed: Object.isSealed(symbols),
      frozen: Object.isFrozen(symbols),
      staticIdentities: {
        root: Context.root === symbols.root,
        effect: Context.effect === symbols.effect,
        filter: Context.filter === symbols.filter,
        isolate: Context.isolate === symbols.isolate,
        intercept: Context.intercept === symbols.intercept,
      },
    },
    dynamic: {
      objectBeforeSetIdentity: accessorRead === firstObject,
      objectAfterAssignmentIdentity: ctx[objectName] === thirdObject,
      functionIdentity: ctx[functionName] === serviceFunction,
      functionReceiverIdentity: ctx[functionName]() === ctx,
      symbolIdentity: ctx[symbolName] === serviceSymbol,
      undefinedValue: ctx[undefinedName] === undefined,
      nullValue: ctx[nullName] === null,
      falseValue: ctx[falseName] === false,
      zeroValue: Object.is(ctx[zeroName], 0),
      emptyValue: ctx[emptyName] === '',
    },
    has: {
      object: objectName in ctx,
      undefined: undefinedName in ctx,
      false: falseName in ctx,
      missing: missingName in ctx,
      getAccessor: 'get' in ctx,
      setAccessor: 'set' in ctx,
      provideAccessor: 'provide' in ctx,
    },
    accessors: {
      getType: typeof getAccessor,
      setType: typeof setAccessor,
      provideType: typeof provideAccessor,
      getFreshIdentity: getAccessor !== ctx.get,
      setFreshIdentity: setAccessor !== ctx.set,
      provideFreshIdentity: provideAccessor !== ctx.provide,
      getIgnoresCallReceiver: accessorRead === firstObject,
      setIgnoresCallReceiver: accessorSetRead === secondObject,
      provideReturnsFunctions: provideResults.every((value) => typeof value === 'function'),
    },
    lookup: {
      ownUndefined: ownOverlay[objectName] === undefined,
      ownFalse: ownOverlay.ownFalse === false,
      ownZero: Object.is(ownOverlay.ownZero, 0),
      ownEmpty: ownOverlay.ownEmpty === '',
      ownServiceProperty: Object.hasOwn(ownOverlay, objectName),
      inheritedReceiver: receiverChild.inheritedReceiver === receiverChild,
      inheritedZero: Object.is(receiverChild.inheritedZero, 0),
      inheritedNotOwn: !Object.hasOwn(receiverChild, 'inheritedZero'),
    },
    receiver: {
      exportedIdentity: symbols.receiver === Symbol.for('cordis.receiver'),
      symbolValueIdentity: receiverOverlay[symbols.receiver] === receiverMarker,
      symbolOwn: Object.hasOwn(receiverOverlay, symbols.receiver),
      inheritedGetterIdentity: receiverChild.inheritedReceiver === receiverChild,
    },
    shadow: {
      exportedIdentity: symbols.shadow === Symbol.for('cordis.shadow'),
      ownOnFirst: Object.hasOwn(shadow, symbols.shadow),
      firstIdentity: shadow[symbols.shadow] === ctx,
      ownOnNested: Object.hasOwn(shadowNested, symbols.shadow),
      nestedIdentity: shadowNested[symbols.shadow] === ctx,
      nestedMetadataInherited: !Object.hasOwn(shadowNested, 'nestedZero'),
      nestedZero: Object.is(shadowNested.nestedZero, 0),
      falsyPreserved: shadow.shadowFalse === false,
    },
    symbols: {
      keyIdentity: symbolOverlay[propertySymbol] === secondPropertySymbol,
      keyHas: propertySymbol in symbolOverlay,
      keyOwn: Object.hasOwn(symbolOverlay, propertySymbol),
      ordinaryIdentity: ctx[ordinarySymbol] === serviceSymbol,
      ordinaryHas: ordinarySymbol in ctx,
      ordinaryOwn: Object.hasOwn(ctx, ordinarySymbol),
    },
    special: {
      privateValue: Object.is(ctx._private, 0),
      privateHas: '_private' in ctx,
      numericValue: ctx[0] === '',
      numericHas: '0' in ctx,
      thenValue: ctx.then === undefined,
      thenHas: 'then' in ctx,
      prototypeValue: ctx.prototype === undefined,
      prototypeHas: 'prototype' in ctx,
    },
    errors: {
      get: captureError(() => ctx[missingName]),
      set: captureError(() => {
        ctx[missingName] = 1
      }),
    },
  }

  current.order.push(`${prefix}:observe`)
  return observations
}

function summarize(shape, observations) {
  const current = state[shape]
  if (!current.baseline) {
    current.baseline = observations
    return observations
  }
  return {
    matchesBaseline: JSON.stringify(observations) === JSON.stringify(current.baseline),
  }
}

function effect(shape, ctx, config) {
  const current = state[shape]
  const generation = ++current.generation
  current.order.push(`${shape}.${generation}:apply:start`)
  const observations = exercise(shape, ctx, generation)
  const exposed = summarize(shape, observations)
  if (config.mode === 'failure') {
    current.order.push(`${shape}.${generation}:apply:throw`)
    const error = new TypeError(`controlled ${shape} Context Proxy failure`)
    checkpoint(shape, 'failure', generation, exposed, {
      error: {
        name: error.name,
        message: error.message,
        typeErrorPrototype: Object.getPrototypeOf(error) === TypeError.prototype,
      },
    })
    throw error
  }
  current.order.push(`${shape}.${generation}:apply:done`)
  checkpoint(shape, 'activate', generation, exposed)
  return async function contextProxyCleanup(...args) {
    current.order.push(`${shape}.${generation}:cleanup:start`)
    await Promise.resolve()
    current.order.push(`${shape}.${generation}:cleanup:done`)
    checkpoint(shape, 'dispose', generation, { matchesBaseline: true }, {
      cleanup: {
        argumentCount: args.length,
        receiverUndefined: this === undefined,
      },
    })
  }
}

const functionPlugin = {
  functionPlugin(ctx, config) {
    return effect('function', ctx, config)
  },
}.functionPlugin

class ConstructorPlugin {
  constructor(ctx, config) {
    return {
      [init]() {
        return effect('constructor', ctx, config)
      },
    }
  }
}

const objectPlugin = {
  name: 'objectPlugin',
  apply(ctx, config) {
    return effect('object', ctx, config)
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
