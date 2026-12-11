import { createHash } from 'node:crypto'
import { readFile, realpath, writeFile } from 'node:fs/promises'
import { join } from 'node:path'
import { readOfficialFixture } from './read-official-exact-fixture.mjs'

const [manifestPath, outputPath, crateRoot, fixtureManifestPath, fixtureRoot, ...completedIds] = process.argv.slice(2)
if (!fixtureRoot || completedIds.length === 0) throw new Error('usage: node write-exact-evidence-receipt.mjs MANIFEST OUTPUT CRATE_ROOT FIXTURE_MANIFEST FIXTURE_ROOT COMPLETED_ID...')
const bytes = await readFile(manifestPath)
const manifest = JSON.parse(bytes)
if (manifest.schemaVersion !== 1 || !Array.isArray(manifest.stages)) throw new Error('invalid exact evidence manifest')
const expectedIds = manifest.stages.map(({ id }) => id)
if (new Set(expectedIds).size !== expectedIds.length) throw new Error('duplicate exact evidence stage id')
if (JSON.stringify(completedIds) !== JSON.stringify(expectedIds)) {
  throw new Error('completed stages must exactly match manifest order; write the receipt only after those commands succeed')
}
const sha256 = bytes => createHash('sha256').update(bytes).digest('hex')
const pinned = new Map(JSON.parse(await readFile(fixtureManifestPath)).files.map(file => [file.path, file]))
const observed = {}
const specialty = manifest.stages.find(stage => stage.id === 'specialty-suite-t036-t053')
observed.specialty = await Promise.all(specialty.targets.map(async target => {
  const path = `tests/${target}.rs`; const bytes = await readFile(join(crateRoot, path)); return { path, sha256: sha256(bytes) }
}))
const officialRoot = await realpath(fixtureRoot)
const full = manifest.stages.find(stage => stage.id === 'unchanged-r5-full-public')
observed.fullPublic = await Promise.all(full.targets.map(async target => {
  const path = `fixtures/scenarios/${target}.mjs`; const expected = pinned.get(path)
  if (!expected) throw new Error(`fixture manifest missing ${path}`)
  const official = await readOfficialFixture(officialRoot, path); const targetBytes = await readFile(join(crateRoot, path))
  const digest = sha256(official)
  if (digest !== expected.sha256 || sha256(targetBytes) !== digest) throw new Error(`unchanged fixture drift: ${path}`)
  return { path, sha256: digest }
}))
const loaderStage = manifest.stages.find(stage => stage.id === 'loader-public-behavior')
for (const [path, expected] of [["fixtures/scenarios/loader-public-behavior.mjs", loaderStage.fixtureSha256], ["artifacts/official-loader-public-behavior.json", loaderStage.oracleSha256]]) {
  if (sha256(await readFile(join(crateRoot, path))) !== expected) throw new Error(`loader behavior digest drift: ${path}`)
}
observed.loader = { fixtureSha256: loaderStage.fixtureSha256, oracleSha256: loaderStage.oracleSha256 }
observed.types = await Promise.all(['fixtures/type-contract.ts', 'tsconfig.official.json', 'tsconfig.target.json'].map(async path => ({ path, sha256: sha256(await readFile(join(crateRoot, path))) })))
await writeFile(outputPath, `${JSON.stringify({
  schemaVersion: 1,
  manifestSha256: createHash('sha256').update(bytes).digest('hex'),
  results: manifest.stages.map(({ id, command, targets }) => ({ id, command, targets, status: 'pass' })),
  observed,
}, null, 2)}\n`)
