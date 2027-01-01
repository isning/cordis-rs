import { singleton as first } from '../modules/singleton.mjs'
import { singleton as second } from '../modules/singleton.mjs'
import { read } from '../modules/cycle-a.mjs'
import { value as tla } from '../modules/tla.mjs'

export async function run() {
  const dynamic = await import('../modules/singleton.mjs')
  return {
    singletonIdentity: first === second && first === dynamic.singleton,
    cycle: read(),
    tla,
  }
}
