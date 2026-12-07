import { Context } from 'cordis'
import { Loader } from '@cordisjs/loader'

export async function run() {
  globalThis.__r5LoaderTrace = []
  const root = new Context()
  const baseUrl = new URL('../modules/', import.meta.url).href
  await root.use(Loader, { baseUrl })
  const id = await root.loader.create({ id: 'fixture', name: './loader-component.mjs', config: { value: 1 } })
  await root.loader.await()
  const entry = root.loader.resolve(id)
  const created = {
    id,
    disabled: entry.disabled,
    innerState: entry.innerFiber?.state,
    count: [...root.loader.entries()].length,
  }
  await root.loader.update(id, { config: { value: 2 } })
  await root.loader.await()
  await new Promise(resolve => setTimeout(resolve, 0))
  root.loader.remove(id)
  await root.loader.await()
  await new Promise(resolve => setTimeout(resolve, 0))
  const remaining = [...root.loader.entries()].length
  await root.fiber.dispose()
  const trace = [...globalThis.__r5LoaderTrace]
  delete globalThis.__r5LoaderTrace
  return { created, trace, remaining }
}
