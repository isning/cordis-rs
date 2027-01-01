import { createHash } from 'node:crypto'
import { readFile, writeFile } from 'node:fs/promises'

const output = process.argv[2]
if (!output) throw new Error('usage: node run-official-actor.mjs OUTPUT')

const fixture = new URL('../fixtures/faults/guest-throw.mjs', import.meta.url)
const source = await readFile(fixture)
let guestError
try {
  await import(`${fixture.href}?official-actor`)
} catch (error) {
  guestError = { name: error.name, message: error.message }
}
if (!guestError) throw new Error('guest error fixture unexpectedly succeeded')

const artifact = {
  schemaVersion: 1,
  engine: 'node-v8',
  sourceSha256: createHash('sha256').update(source).digest('hex'),
  guestError,
}
await writeFile(output, `${JSON.stringify(artifact, null, 2)}\n`)
