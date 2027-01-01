import { Context } from 'cordis'

function descriptor(value, key) {
  const current = Object.getOwnPropertyDescriptor(value, key)
  return {
    writable: current?.writable,
    enumerable: current?.enumerable,
    configurable: current?.configurable,
  }
}

export async function run() {
  const order = []
  order.push('construct:first')
  const first = new Context()
  order.push('construct:second')
  const second = new Context()
  const firstRoot = first[Context.root]
  const secondRoot = second[Context.root]
  const firstFiber = first.fiber
  const secondFiber = second.fiber

  order.push('derive:before-dispose')
  const extended = first.extend({ marker: 'extended' })
  const isolated = first.isolate('demo')
  const intercepted = first.intercept('logger', { level: 3 })

  order.push('dispose:request:first')
  const firstDispose = firstFiber.dispose()
  order.push('dispose:request:second')
  const repeatedDispose = firstFiber.dispose()
  const [firstResult, repeatedResult] = await Promise.all([
    firstDispose,
    repeatedDispose,
  ])
  order.push('dispose:settled')

  order.push('derive:after-dispose')
  const afterDispose = first.extend({ marker: 'after-dispose' })
  const isolatedAfterDispose = first.isolate('after')
  const interceptedAfterDispose = first.intercept('after', { enabled: true })

  order.push('construct:fresh')
  const fresh = new Context()
  const freshFiber = fresh.fiber

  const trace = {
    roots: {
      firstCycle: firstRoot === first && firstRoot[Context.root] === firstRoot,
      secondCycle: secondRoot === second && secondRoot[Context.root] === secondRoot,
      independent: firstRoot !== secondRoot,
      freshIndependent: fresh[Context.root] !== firstRoot && fresh[Context.root] !== secondRoot,
    },
    fibers: {
      distinct: firstFiber !== secondFiber && firstFiber !== freshFiber,
      rootUids: [firstFiber.uid, secondFiber.uid, freshFiber.uid],
      rootNames: [firstFiber.name, secondFiber.name, freshFiber.name],
      states: [firstFiber.state, secondFiber.state, freshFiber.state],
      contextIdentity: [
        firstFiber.ctx === first,
        secondFiber.ctx === second,
        freshFiber.ctx === fresh,
      ],
      derivedShareFiber: [extended, isolated, intercepted]
        .every((value) => value.fiber === firstFiber),
    },
    ownSurface: {
      root: Object.hasOwn(first, Context.root),
      isolate: Object.hasOwn(first, Context.isolate),
      intercept: Object.hasOwn(first, Context.intercept),
      baseUrl: Object.hasOwn(first, 'baseUrl'),
      fiber: Object.hasOwn(first, 'fiber'),
      rootDescriptor: descriptor(first, Context.root),
      isolateDescriptor: descriptor(first, Context.isolate),
      interceptDescriptor: descriptor(first, Context.intercept),
      baseUrlDescriptor: descriptor(first, 'baseUrl'),
      fiberDescriptor: descriptor(first, 'fiber'),
    },
    derivation: {
      prototypes: [
        Object.getPrototypeOf(extended) === first,
        Object.getPrototypeOf(isolated) === first,
        Object.getPrototypeOf(intercepted) === first,
      ],
      roots: [extended, isolated, intercepted]
        .every((value) => value[Context.root] === first),
      extendedMarker: extended.marker,
      isolateOwn: Object.hasOwn(isolated[Context.isolate], 'demo'),
      isolatePrototype: Object.getPrototypeOf(isolated[Context.isolate]) === first[Context.isolate],
      interceptOwn: Object.hasOwn(intercepted[Context.intercept], 'logger'),
      interceptPrototype: Object.getPrototypeOf(intercepted[Context.intercept]) === first[Context.intercept],
    },
    repeatedDispose: {
      distinctPromises: firstDispose !== repeatedDispose,
      promiseTags: [
        Object.prototype.toString.call(firstDispose),
        Object.prototype.toString.call(repeatedDispose),
      ],
      resultsUndefined: firstResult === undefined && repeatedResult === undefined,
      stateUnchanged: firstFiber.state === 2,
      contextStillValid: Context.is(first) && first[Context.root] === first,
    },
    afterDispose: {
      extendPrototype: Object.getPrototypeOf(afterDispose) === first,
      extendMarker: afterDispose.marker,
      rootIdentity: afterDispose[Context.root] === first,
      isolateOwn: Object.hasOwn(isolatedAfterDispose[Context.isolate], 'after'),
      interceptOwn: Object.hasOwn(interceptedAfterDispose[Context.intercept], 'after'),
      fiberIdentity: [afterDispose, isolatedAfterDispose, interceptedAfterDispose]
        .every((value) => value.fiber === firstFiber),
    },
    order,
  }

  await secondFiber.dispose()
  await freshFiber.dispose()
  order.push('cleanup:settled')
  return trace
}

export async function runFailure() {
  const first = new Context()
  const second = new Context()
  first.extend({ marker: 'failure-derived' })
  await first.fiber.dispose()
  if (first[Context.root] !== first || second[Context.root] !== second) {
    throw new Error('failure fixture lost a Context root')
  }
  throw new RangeError('controlled Context construction failure')
}
