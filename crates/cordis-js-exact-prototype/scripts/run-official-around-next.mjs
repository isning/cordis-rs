import { createHash } from 'node:crypto'
import { mkdir, readFile, symlink, writeFile } from 'node:fs/promises'
import { basename, dirname, resolve } from 'node:path'
import { pathToFileURL } from 'node:url'

const [officialPackage, fixture, workRoot, output] = process.argv.slice(2)
if (!officialPackage || !fixture || !workRoot || !output) {
  throw new Error('usage: node run-official-around-next.mjs OFFICIAL_PACKAGE FIXTURE WORK_ROOT OUTPUT')
}

await mkdir(`${workRoot}/node_modules`, { recursive: true })
await symlink(resolve(officialPackage), `${workRoot}/node_modules/cordis`, 'dir').catch((error) => {
  if (error.code !== 'EEXIST') throw error
})
const bytes = await readFile(fixture)
const copied = `${workRoot}/${basename(fixture)}`
await writeFile(copied, bytes)
const { errorRecord, run, runDoubleFailure, runStaleFailure } = await import(`${pathToFileURL(copied).href}?official`)
const failures = {}
for (const [phase, workload] of [
  ['listener', runDoubleFailure],
  ['after-dispose', runStaleFailure],
]) {
  try {
    await workload()
  } catch (error) {
    failures[phase] = errorRecord(error)
  }
}
const artifact = {
  schemaVersion: 1,
  cordis: {
    version: '4.0.0-rc.13',
    commit: '911b19dc13d7c48475ac015682be4d6677d31491',
  },
  fixtureSha256: createHash('sha256').update(bytes).digest('hex'),
  trace: await run(),
  failures,
}
await mkdir(dirname(output), { recursive: true })
await writeFile(output, `${JSON.stringify(artifact, null, 2)}\n`)
