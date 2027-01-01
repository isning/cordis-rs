import { Context, symbols } from 'cordis'

export async function run() {
  const first = new Context()
  const second = new Context()
  const marker = Symbol('marker')
  const extended = first.extend({ marker })
  const isolated = first.isolate('demo')
  const intercepted = first.intercept('logger', { level: 3 })
  const result = {
    isContext: Context.is(first),
    rejectsPlainObject: Context.is({}) === false,
    rootIdentity: first[Context.root] === first,
    rootsIndependent: first[Context.root] !== second[Context.root],
    rootFiberUid: first.fiber.uid,
    staticSymbols: {
      root: Context.root === Symbol.for('cordis.root'),
      effect: Context.effect === Symbol.for('cordis.effect'),
      filter: Context.filter === Symbol.for('cordis.filter'),
      isolate: Context.isolate === Symbol.for('cordis.isolate'),
      intercept: Context.intercept === Symbol.for('cordis.intercept'),
    },
    exportedSymbolsMatch: symbols.root === Context.root && symbols.effect === Context.effect,
    extendPrototype: Object.getPrototypeOf(extended) === first,
    extendMetadata: extended.marker === marker,
    isolateOwnLabel: Object.hasOwn(isolated[Context.isolate], 'demo'),
    isolatePrototype: Object.getPrototypeOf(isolated[Context.isolate]) === first[Context.isolate],
    interceptOwnConfig: Object.hasOwn(intercepted[Context.intercept], 'logger'),
    interceptPrototype: Object.getPrototypeOf(intercepted[Context.intercept]) === first[Context.intercept],
  }
  await first.fiber.dispose()
  await second.fiber.dispose()
  return result
}
