import { createHash } from 'node:crypto'
import { readFile, writeFile } from 'node:fs/promises'
import { pathToFileURL } from 'node:url'

const [cordisRoot, output] = process.argv.slice(2)
if (!cordisRoot || !output) {
  throw new Error('usage: node run-official-domain-lease.mjs CORDIS_ROOT OUTPUT')
}

const coreUrl = pathToFileURL(`${cordisRoot}/packages/core/lib/index.js`)
const fixtureUrl = new URL('../fixtures/scenarios/domain-lease.mjs', import.meta.url)
const fixtureSource = await readFile(fixtureUrl)
const singletonSource = await readFile(new URL('../fixtures/modules/singleton.mjs', import.meta.url))
const { Context } = await import(coreUrl)
const { activate, dispose, fail } = await import(fixtureUrl)
const { singleton } = await import(new URL('../fixtures/modules/singleton.mjs', import.meta.url))
const root = new Context()
const activations = []
const disposals = []

function component(label) {
  return () => {
    activations.push(activate(label, singleton))
    return () => disposals.push(dispose(label))
  }
}

const first = await root.use(component('first'))
const second = await root.use(component('second'))
let failure
try {
  await root.use(() => fail())
} catch (error) {
  failure = { name: error.name, message: error.message }
}
if (!failure) throw new Error('controlled domain activation failure unexpectedly succeeded')
await first.dispose()
await second.dispose()
await root.fiber.dispose()

const artifact = {
  schemaVersion: 1,
  cordis: {
    version: '4.0.0-rc.13',
    commit: '911b19dc13d7c48475ac015682be4d6677d31491',
  },
  fixtureIntegrity: {
    domainLeaseSha256: createHash('sha256').update(fixtureSource).digest('hex'),
    singletonSha256: createHash('sha256').update(singletonSource).digest('hex'),
  },
  activations,
  failure,
  disposals,
}
await writeFile(output, `${JSON.stringify(artifact, null, 2)}\n`)
