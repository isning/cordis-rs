import { singleton as staticSingleton } from '../modules/singleton.mjs'
import { read } from '../modules/cycle-a.mjs'

const domainSingleton = Symbol.for('cordis.t050.domain-singleton')

export async function run() {
  const firstDynamic = await import('../modules/singleton.mjs')
  const secondDynamic = await import('../modules/singleton.mjs')
  if (globalThis[domainSingleton] === undefined) {
    globalThis[domainSingleton] = staticSingleton
  }

  return {
    staticDynamicIdentity:
      staticSingleton === firstDynamic.singleton &&
      firstDynamic.singleton === secondDynamic.singleton,
    crossEntryIdentity:
      globalThis[domainSingleton] === staticSingleton,
    cycle: read(),
  }
}

export async function runFailure() {
  await import('../modules/singleton.mjs')
  read()
  throw new TypeError('controlled module identity failure')
}
