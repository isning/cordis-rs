import { createHash } from 'node:crypto'
import { readFile, writeFile } from 'node:fs/promises'
import { registerHooks } from 'node:module'
import { pathToFileURL } from 'node:url'

const [cordisRoot, output] = process.argv.slice(2)
if (!cordisRoot || !output) {
  throw new Error('usage: node run-official-context-proxy.mjs CORDIS_ROOT OUTPUT')
}

const officialEntry = pathToFileURL(`${cordisRoot}/packages/core/lib/index.js`)
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === 'cordis') return { url: officialEntry.href, shortCircuit: true }
    return nextResolve(specifier, context)
  },
})

const fixture = new URL('../fixtures/scenarios/context-proxy.mjs', import.meta.url)
const {
  components,
  successConfigs,
  failureConfigs,
  allCheckpoints,
} = await import(fixture)
const { Context } = await import(officialEntry)
const root = new Context()
const failures = {}

for (const shape of ['function', 'constructor', 'object']) {
  const fiber = root.use(components[shape], successConfigs[shape])
  await fiber
  await fiber.restart()
  await fiber.dispose()

  const failed = root.use(components[shape], failureConfigs[shape])
  try {
    await failed
  } catch (error) {
    if (!(error instanceof TypeError) || error.message !== `controlled ${shape} Context Proxy failure`) throw error
    failures[shape] = {
      phase: 'activate',
      terminal: 'instance-closed-domain-running',
      name: error.name,
      message: error.message,
      typeErrorPrototype: Object.getPrototypeOf(error) === TypeError.prototype,
    }
  }
  if (!failures[shape]) throw new Error(`${shape} Context Proxy failure fixture unexpectedly succeeded`)
  await failed.dispose()
}
await root.fiber.dispose()

const fixtureBytes = await readFile(fixture)
await writeFile(
  output,
  `${JSON.stringify(
    {
      schemaVersion: 1,
      cordis: {
        version: '4.0.0-rc.13',
        commit: '911b19dc13d7c48475ac015682be4d6677d31491',
      },
      fixtureSha256: createHash('sha256').update(fixtureBytes).digest('hex'),
      pluginNames: Object.fromEntries(
        Object.entries(components).map(([shape, component]) => [shape, component.name]),
      ),
      checkpoints: allCheckpoints(),
      failures,
    },
    null,
    2,
  )}\n`,
)
