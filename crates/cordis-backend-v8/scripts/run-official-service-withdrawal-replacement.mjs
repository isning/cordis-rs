import { createHash } from 'node:crypto'
import { readFile, writeFile } from 'node:fs/promises'
import { registerHooks } from 'node:module'
import { pathToFileURL } from 'node:url'

const [cordisRoot, output] = process.argv.slice(2)
if (!cordisRoot || !output) {
  throw new Error('usage: node run-official-service-withdrawal-replacement.mjs CORDIS_ROOT OUTPUT')
}

const officialEntry = pathToFileURL(`${cordisRoot}/packages/core/lib/index.js`)
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === 'cordis') return { url: officialEntry.href, shortCircuit: true }
    return nextResolve(specifier, context)
  },
})

const fixture = new URL('../fixtures/scenarios/service-withdrawal-replacement.mjs', import.meta.url)
const { consumer, provider, remainingCheckpoints } = await import(fixture)
const { Context, FiberState } = await import('cordis')
const root = new Context()

const firstProvider = root.use(provider)
await firstProvider
const consumerFiber = root.use(consumer)
await consumerFiber

await firstProvider.dispose()
const pendingAfterWithdrawal = consumerFiber.state === FiberState.PENDING

const replacementProvider = root.use(provider)
await replacementProvider
await consumerFiber
const activeAfterReplacement = consumerFiber.state === FiberState.ACTIVE

await replacementProvider.restart()
await consumerFiber
const activeAfterRestart = consumerFiber.state === FiberState.ACTIVE

let failure
try {
  await root.plugin(consumer, { fail: true })
} catch (error) {
  failure = {
    name: error.name,
    message: error.message,
    typeErrorPrototype: Object.getPrototypeOf(error) === TypeError.prototype,
  }
}
if (!failure) throw new Error('replacement consumer failure fixture unexpectedly succeeded')

await consumerFiber.dispose()
await replacementProvider.dispose()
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
  pendingAfterWithdrawal,
  activeAfterReplacement,
  activeAfterRestart,
  checkpoints: remainingCheckpoints(),
  failure,
}, null, 2)}\n`)
