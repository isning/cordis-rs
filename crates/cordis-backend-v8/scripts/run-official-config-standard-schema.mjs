import { createHash } from 'node:crypto'
import { readFile, writeFile } from 'node:fs/promises'
import { registerHooks } from 'node:module'
import { pathToFileURL } from 'node:url'

const [cordisRoot, output] = process.argv.slice(2)
if (!cordisRoot || !output) {
  throw new Error('usage: node run-official-config-standard-schema.mjs CORDIS_ROOT OUTPUT')
}

const officialEntry = pathToFileURL(`${cordisRoot}/packages/core/lib/index.js`)
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === 'cordis') return { url: officialEntry.href, shortCircuit: true }
    return nextResolve(specifier, context)
  },
})

const fixture = new URL('../fixtures/scenarios/config-standard-schema.mjs', import.meta.url)
const { components, configs, takeTrace, describeError } = await import(fixture)
const { Context, FiberState, ValidationError } = await import(officialEntry)
const root = new Context()
const cases = {}

function stateOf(fiber) {
  return FiberState[fiber.state].toLowerCase()
}

async function record(shape, label, fiber, operation) {
  try {
    await operation()
    cases[shape].push({ label, outcome: 'fulfilled', state: stateOf(fiber), trace: takeTrace(shape) })
  } catch (error) {
    cases[shape].push({
      label,
      outcome: 'rejected',
      state: stateOf(fiber),
      trace: takeTrace(shape),
      error: describeError(error, ValidationError),
    })
  }
}

for (const shape of ['function', 'constructor', 'object']) {
  cases[shape] = []
  const component = components[shape]
  const fiber = root.use(component, configs[shape].success)
  await record(shape, 'initial', fiber, () => fiber)
  await record(shape, 'restart', fiber, () => fiber.restart())
  await record(shape, 'dispose', fiber, () => fiber.dispose())

  const defaulted = root.use(component)
  await record(shape, 'default', defaulted, () => defaulted)
  await record(shape, 'default-dispose', defaulted, () => defaulted.dispose())

  const invalid = root.use(component, configs[shape].invalid)
  await record(shape, 'invalid', invalid, () => invalid)
  await record(shape, 'invalid-dispose', invalid, () => invalid.dispose())

  const recovered = root.use(component, configs[shape].success)
  await record(shape, 'recovery', recovered, () => recovered)
  await record(shape, 'recovery-dispose', recovered, () => recovered.dispose())

  const asyncConfig = root.use(component, configs[shape].async)
  await record(shape, 'async-validation', asyncConfig, () => asyncConfig)
  await record(shape, 'async-dispose', asyncConfig, () => asyncConfig.dispose())
}
await root.fiber.dispose()

const fixtureBytes = await readFile(fixture)
await writeFile(
  output,
  `${JSON.stringify({
    schemaVersion: 1,
    cordis: {
      version: '4.0.0-rc.13',
      commit: '911b19dc13d7c48475ac015682be4d6677d31491',
    },
    fixtureSha256: createHash('sha256').update(fixtureBytes).digest('hex'),
    pluginNames: Object.fromEntries(
      Object.entries(components).map(([shape, component]) => [shape, component.name]),
    ),
    cases,
  }, null, 2)}\n`,
)
