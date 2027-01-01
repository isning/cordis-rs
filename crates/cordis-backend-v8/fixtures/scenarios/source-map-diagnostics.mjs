import { Context } from 'cordis'
import { mappedFailure } from '../source-map/mapped-valid.mjs'
import { missingMapFailure } from '../source-map/mapped-missing.mjs'
import { malformedMapFailure } from '../source-map/mapped-malformed.mjs'

function descriptorShape(error) {
  return Reflect.ownKeys(error).map((key) => {
    const descriptor = Object.getOwnPropertyDescriptor(error, key)
    return {
      key: typeof key === 'symbol' ? `symbol:${key.description ?? ''}` : key,
      enumerable: descriptor.enumerable,
      configurable: descriptor.configurable,
      writable: 'writable' in descriptor ? descriptor.writable : null,
      getter: typeof descriptor.get === 'function',
      setter: typeof descriptor.set === 'function',
    }
  })
}

async function observeFailure(label, callback, observe) {
  try {
    await callback()
  } catch (error) {
    const identity = error
    const prototype = Object.getPrototypeOf(error)
    const cause = error.cause
    const stack = error.stack
    const descriptors = JSON.stringify(descriptorShape(error))
    observe(label, error)
    return {
      name: error.name,
      message: error.message,
      sameIdentity: error === identity,
      samePrototype: Object.getPrototypeOf(error) === prototype,
      sameCause: error.cause === cause,
      sameStack: error.stack === stack,
      sameDescriptors: JSON.stringify(descriptorShape(error)) === descriptors,
      stackNamesGeneratedSource: stack.includes('/source-map/mapped-'),
    }
  }
  throw new Error(`${label} did not fail`)
}

export async function run(observe = () => {}) {
  if (typeof Context !== 'function') throw new Error('Cordis Context is unavailable')
  return {
    mapped: await observeFailure('mapped', mappedFailure, observe),
    missing: await observeFailure('missing', missingMapFailure, observe),
    malformed: await observeFailure('malformed', malformedMapFailure, observe),
  }
}
