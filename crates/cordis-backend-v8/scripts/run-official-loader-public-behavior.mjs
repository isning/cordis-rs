import { createHash } from 'node:crypto'
import { readFile, writeFile } from 'node:fs/promises'
import { registerHooks } from 'node:module'
import { pathToFileURL } from 'node:url'

const [cordisRoot, output] = process.argv.slice(2)
if (!cordisRoot || !output) {
  throw new Error('usage: node run-official-loader-public-behavior.mjs CORDIS_ROOT OUTPUT')
}

const coreEntry = pathToFileURL(`${cordisRoot}/packages/core/lib/index.js`)
const loaderEntry = pathToFileURL(`${cordisRoot}/packages/loader/lib/index.js`)
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === 'cordis') return { url: coreEntry.href, shortCircuit: true }
    if (specifier === '@cordisjs/loader') return { url: loaderEntry.href, shortCircuit: true }
    return nextResolve(specifier, context)
  },
})

const fixture = new URL('../fixtures/scenarios/loader-public-behavior.mjs', import.meta.url)
const trace = await (await import(fixture)).run()
const fixtureBytes = await readFile(fixture)
await writeFile(output, `${JSON.stringify({
  schemaVersion: 1,
  cordis: { version: '4.0.0-rc.13', commit: '911b19dc13d7c48475ac015682be4d6677d31491' },
  fixtureSha256: createHash('sha256').update(fixtureBytes).digest('hex'),
  trace,
}, null, 2)}\n`)
