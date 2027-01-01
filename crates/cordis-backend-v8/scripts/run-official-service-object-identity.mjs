import { createHash } from 'node:crypto'
import { readFile, writeFile } from 'node:fs/promises'
import { registerHooks } from 'node:module'
import { pathToFileURL } from 'node:url'

const [cordisRoot, output] = process.argv.slice(2)
if (!cordisRoot || !output) {
  throw new Error('usage: node run-official-service-object-identity.mjs CORDIS_ROOT OUTPUT')
}

const officialEntry = pathToFileURL(`${cordisRoot}/packages/core/lib/index.js`)
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === 'cordis') return { url: officialEntry.href, shortCircuit: true }
    return nextResolve(specifier, context)
  },
})

const fixture = new URL('../fixtures/scenarios/service-object-identity.mjs', import.meta.url)
const { provider, consumer, remainingCheckpoints } = await import(fixture)
const { Context } = await import('cordis')
const root = new Context()

const providerFiber = root.use(provider)
await providerFiber

const consumerFiber = root.use(consumer)
await consumerFiber

await consumerFiber.restart()

await consumerFiber.dispose()

let failure
try {
  await root.use(consumer, { fail: true })
} catch (error) {
  failure = {
    name: error.name,
    message: error.message,
    typeErrorPrototype: Object.getPrototypeOf(error) === TypeError.prototype,
  }
}
if (!failure) throw new Error('service identity failure fixture unexpectedly succeeded')

const recovered = root.use(consumer)
await recovered
await recovered.dispose()

await providerFiber.dispose()
await root.fiber.dispose()

const fixtureBytes = await readFile(fixture)
const officialBytes = await readFile(officialEntry)
await writeFile(output, `${JSON.stringify({
  schemaVersion: 1,
  cordis: {
    version: '4.0.0-rc.13',
    commit: '911b19dc13d7c48475ac015682be4d6677d31491',
  },
  fixtureSha256: createHash('sha256').update(fixtureBytes).digest('hex'),
  officialKernelSha256: createHash('sha256').update(officialBytes).digest('hex'),
  checkpoints: remainingCheckpoints(),
  failure,
}, null, 2)}\n`)
