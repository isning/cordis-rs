import { createHash } from 'node:crypto'
import { readFile, writeFile } from 'node:fs/promises'
import { registerHooks } from 'node:module'
import { pathToFileURL } from 'node:url'

const [cordisRoot, hostFacadePath, output] = process.argv.slice(2)
if (!cordisRoot || !hostFacadePath || !output) {
  throw new Error(
    'usage: node run-official-virtual-cordis.mjs CORDIS_ROOT HOST_FACADE OUTPUT',
  )
}

const officialEntry = pathToFileURL(`${cordisRoot}/packages/core/lib/index.js`)
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === 'cordis') return { url: officialEntry.href, shortCircuit: true }
    return nextResolve(specifier, context)
  },
})

const fixture = new URL('../fixtures/scenarios/virtual-cordis.mjs', import.meta.url)
const fixtureModule = await import(fixture)
const success = await fixtureModule.run()
let failure
try {
  await fixtureModule.runFailure()
} catch (error) {
  if (!(error instanceof TypeError) || error.message !== 'controlled virtual cordis failure') throw error
  failure = {
    phase: 'activate',
    terminal: 'instance-closed-domain-running',
    name: error.name,
    message: error.message,
  }
}
if (!failure) throw new Error('virtual cordis failure fixture unexpectedly succeeded')
const fixtureBytes = await readFile(fixture)
const officialBytes = await readFile(officialEntry)
const facadeBytes = await readFile(hostFacadePath)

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
      officialKernelSha256: createHash('sha256').update(officialBytes).digest('hex'),
      hostFacadeSha256: createHash('sha256').update(facadeBytes).digest('hex'),
      success,
      failure,
    },
    null,
    2,
  )}\n`,
)
