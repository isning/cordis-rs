import { createHash } from 'node:crypto'
import { readFile, writeFile } from 'node:fs/promises'
import { registerHooks } from 'node:module'
import { pathToFileURL } from 'node:url'

const [cordisRoot, output] = process.argv.slice(2)
if (!cordisRoot || !output) {
  throw new Error('usage: node run-official-mixin-configured-inject.mjs CORDIS_ROOT OUTPUT')
}

const officialEntry = pathToFileURL(`${cordisRoot}/packages/core/lib/index.js`)
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === 'cordis') return { url: officialEntry.href, shortCircuit: true }
    return nextResolve(specifier, context)
  },
})

const fixture = new URL('../fixtures/scenarios/mixin-configured-inject.mjs', import.meta.url)
const {
  arrayConsumer,
  consumer,
  mixinPlugin,
  manualMixinPlugin,
  optionalProvider,
  partialConflictMixinPlugin,
  provider,
  remainingCheckpoints,
} = await import(fixture)
const { Context, FiberState } = await import('cordis')
const root = new Context()

let mixinFiber = root.use(mixinPlugin)
await mixinFiber

const consumerFiber = root.use(consumer)
await Promise.resolve()
const pendingBeforeRequired = consumerFiber.state === FiberState.PENDING

const providerFiber = root.use(provider)
await providerFiber
await consumerFiber

const arrayConsumerFiber = root.use(arrayConsumer)
await arrayConsumerFiber
await arrayConsumerFiber.dispose()

const optionalFiber = root.use(optionalProvider)
await optionalFiber
await consumerFiber.restart()

await mixinFiber.dispose()
let failure
try {
  await consumerFiber.restart()
} catch (error) {
  failure = {
    name: error.name,
    message: error.message,
    errorPrototype: Object.getPrototypeOf(error) === Error.prototype,
    typeErrorPrototype: Object.getPrototypeOf(error) === TypeError.prototype,
  }
}
if (!failure) throw new Error('mixin removal fixture unexpectedly succeeded')
await consumerFiber.dispose()

mixinFiber = root.use(mixinPlugin)
await mixinFiber
let mixinConflictFailure
try {
  await root.plugin(partialConflictMixinPlugin)
} catch (error) {
  mixinConflictFailure = {
    name: error.name,
    message: error.message,
    errorPrototype: Object.getPrototypeOf(error) === Error.prototype,
    typeErrorPrototype: Object.getPrototypeOf(error) === TypeError.prototype,
  }
}
if (!mixinConflictFailure) throw new Error('mixin conflict fixture unexpectedly succeeded')
const recovered = root.use(consumer)
await recovered
await recovered.dispose()

await optionalFiber.dispose()
await providerFiber.dispose()
await mixinFiber.dispose()

const manualMixinFiber = root.use(manualMixinPlugin)
await manualMixinFiber
const postManualMixinFiber = root.use(mixinPlugin)
await postManualMixinFiber
await postManualMixinFiber.dispose()
await manualMixinFiber.dispose()

let mixinActivationFailure
try {
  await root.plugin(mixinPlugin, { fail: true })
} catch (error) {
  mixinActivationFailure = {
    name: error.name,
    message: error.message,
    errorPrototype: Object.getPrototypeOf(error) === Error.prototype,
    typeErrorPrototype: Object.getPrototypeOf(error) === TypeError.prototype,
  }
}
if (!mixinActivationFailure) throw new Error('controlled mixin failure fixture unexpectedly succeeded')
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
  pendingBeforeRequired,
  checkpoints: remainingCheckpoints(),
  failure,
  mixinConflictFailure,
  mixinActivationFailure,
}, null, 2)}\n`)
