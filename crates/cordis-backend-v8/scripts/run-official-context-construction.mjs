import { createHash } from 'node:crypto'
import { readFile, writeFile } from 'node:fs/promises'
import { registerHooks } from 'node:module'
import { pathToFileURL } from 'node:url'

const [cordisRoot, output] = process.argv.slice(2)
if (!cordisRoot || !output) {
  throw new Error('usage: node run-official-context-construction.mjs CORDIS_ROOT OUTPUT')
}

const officialEntry = pathToFileURL(`${cordisRoot}/packages/core/lib/index.js`)
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === 'cordis') return { url: officialEntry.href, shortCircuit: true }
    return nextResolve(specifier, context)
  },
})

const fixture = new URL('../fixtures/scenarios/context-construction.mjs', import.meta.url)
const { run, runFailure } = await import(fixture)
const success = await run()
let failure
try {
  await runFailure()
} catch (error) {
  if (!(error instanceof RangeError) || error.message !== 'controlled Context construction failure') throw error
  failure = {
    phase: 'activate',
    terminal: 'instance-closed-domain-running',
    name: error.name,
    message: error.message,
    rangeErrorPrototype: Object.getPrototypeOf(error) === RangeError.prototype,
  }
}
if (!failure) throw new Error('Context construction failure fixture unexpectedly succeeded')
const recovery = await run()
const fixtureBytes = await readFile(fixture)

await writeFile(output, `${JSON.stringify({
  schemaVersion: 1,
  cordis: {
    version: '4.0.0-rc.13',
    commit: '911b19dc13d7c48475ac015682be4d6677d31491',
  },
  fixtureSha256: createHash('sha256').update(fixtureBytes).digest('hex'),
  success,
  failure,
  recoveryMatches: JSON.stringify(recovery) === JSON.stringify(success),
}, null, 2)}\n`)
