import { createHash } from 'node:crypto'
import { readFile, writeFile } from 'node:fs/promises'
import { createRequire, registerHooks } from 'node:module'
import { pathToFileURL } from 'node:url'

const [kernelPath, output] = process.argv.slice(2)
if (!kernelPath || !output) {
  throw new Error('usage: node run-official-service-reentry.mjs OFFICIAL_KERNEL OUTPUT')
}
const sha256 = bytes => createHash('sha256').update(bytes).digest('hex')
const kernel = pathToFileURL(kernelPath)
const kernelDigest = sha256(await readFile(kernel))
if (kernelDigest !== 'c09e3471a0d5381d4dd2f540cd1f7b95f7cee4b72dea593e9dc28acd4ded0811') {
  throw new Error('expected the pinned Cordis rc.13 kernel')
}
const resolve = createRequire(kernel).resolve
const cosmokit = JSON.parse(await readFile(resolve('cosmokit/package.json'), 'utf8'))
if (cosmokit.version !== '1.8.1') throw new Error('expected cosmokit 1.8.1')
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === 'cordis') return { url: kernel.href, shortCircuit: true }
    return nextResolve(specifier, context)
  },
})

const fixture = new URL('../fixtures/scenarios/service-reentry.mjs', import.meta.url)
const { provider, consumer, remainingCheckpoints } = await import(fixture)
const { Context } = await import('cordis')
const root = new Context()
try {
  for (let revision = 1; revision <= 2; revision++) {
    const providerFiber = root.use(provider)
    await providerFiber
    const consumerFiber = root.use(consumer)
    await consumerFiber
    await consumerFiber.dispose()
    await providerFiber.dispose()
  }
} finally {
  await root.fiber.dispose()
}

await writeFile(output, `${JSON.stringify({
  schemaVersion: 1,
  cordis: { version: '4.0.0-rc.13', commit: '911b19dc13d7c48475ac015682be4d6677d31491' },
  fixtureSha256: sha256(await readFile(fixture)),
  officialKernelSha256: kernelDigest,
  checkpoints: remainingCheckpoints(),
}, null, 2)}\n`)
