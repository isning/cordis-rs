import { createHash } from 'node:crypto'
import { readFile, writeFile } from 'node:fs/promises'

const output = process.argv[2]
if (!output) throw new Error('usage: node run-official-module-identity.mjs OUTPUT')

const fixture = new URL('../fixtures/scenarios/module-identity.mjs', import.meta.url)
const entrySource = `import { run } from ${JSON.stringify(fixture.href)}; export default await run()`
const entry = (nonce) => `data:text/javascript,${encodeURIComponent(entrySource)}#entry-${nonce}`
const firstEntry = await import(entry(1))
const secondEntry = await import(entry(2))
const failureSource = `import { runFailure } from ${JSON.stringify(fixture.href)}; await runFailure()`
let failure
try {
  await import(`data:text/javascript,${encodeURIComponent(failureSource)}#failure`)
} catch (error) {
  if (!(error instanceof TypeError) || error.message !== 'controlled module identity failure') throw error
  failure = {
    phase: 'activate',
    terminal: 'instance-closed-domain-running',
    name: error.name,
    message: error.message,
  }
}
if (!failure) throw new Error('module identity failure fixture unexpectedly succeeded')
const artifact = {
  schemaVersion: 1,
  engine: 'node-v8',
  sourceSha256: createHash('sha256').update(await readFile(fixture)).digest('hex'),
  runs: [firstEntry.default, secondEntry.default],
  failure,
}

await writeFile(output, `${JSON.stringify(artifact, null, 2)}\n`)
