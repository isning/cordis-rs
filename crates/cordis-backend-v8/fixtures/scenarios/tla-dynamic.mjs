import { singleton as staticSingleton } from '../modules/singleton.mjs'

const moduleOrder = ['module-start']
const tlaValue = await Promise.resolve('tla-settled')
moduleOrder.push(tlaValue)

export async function runAllowed() {
  const order = [...moduleOrder, 'run-start']
  const dynamic = await import('../modules/singleton.mjs')
  order.push('dynamic-settled')
  return {
    value: tlaValue,
    singletonIdentity: staticSingleton === dynamic.singleton,
    order,
  }
}

export async function runDenied() {
  await import('node:fs')
}
