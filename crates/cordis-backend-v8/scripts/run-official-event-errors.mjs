import { createHash } from 'node:crypto'
import { mkdir, readFile, writeFile } from 'node:fs/promises'
import { basename, dirname } from 'node:path'
import { pathToFileURL } from 'node:url'
import { linkOfficialCordis } from './link-official-cordis.mjs'

const [officialPackage, fixture, workRoot, output] = process.argv.slice(2)
if (!officialPackage || !fixture || !workRoot || !output) {
  throw new Error('usage: node run-official-event-errors.mjs OFFICIAL_PACKAGE FIXTURE WORK_ROOT OUTPUT')
}

await linkOfficialCordis(officialPackage, workRoot)
const bytes = await readFile(fixture)
const copied = `${workRoot}/${basename(fixture)}`
await writeFile(copied, bytes)
const { errorRecord, run, runFailure } = await import(`${pathToFileURL(copied).href}?official`)
let terminalFailure
try {
  await runFailure()
} catch (error) {
  if (!(error instanceof AggregateError)) throw error
  terminalFailure = {
    ...errorRecord(error),
    aggregatePrototype: error instanceof AggregateError,
    errors: error.errors?.map(errorRecord),
  }
}
if (!terminalFailure) throw new Error('event failure fixture unexpectedly succeeded')
const artifact = {
  schemaVersion: 1,
  cordis: {
    version: '4.0.0-rc.13',
    commit: '911b19dc13d7c48475ac015682be4d6677d31491',
  },
  fixtureSha256: createHash('sha256').update(bytes).digest('hex'),
  trace: await run(),
  terminalFailure,
}
await mkdir(dirname(output), { recursive: true })
await writeFile(output, `${JSON.stringify(artifact, null, 2)}\n`)
