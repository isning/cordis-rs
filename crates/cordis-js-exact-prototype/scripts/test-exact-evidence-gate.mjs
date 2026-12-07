import { mkdir, readFile, writeFile } from 'node:fs/promises'
import { join } from 'node:path'
import { spawnSync } from 'node:child_process'

const [validator, source, fixtureManifest, fixtureRoot, evidenceManifest, receipt, matrix, dir] = process.argv.slice(2)
if (!dir) throw new Error('usage: node test-exact-evidence-gate.mjs VALIDATOR SOURCE FIXTURE_MANIFEST FIXTURE_ROOT EVIDENCE_MANIFEST RECEIPT MATRIX WORK_DIR')
await mkdir(dir, { recursive: true })
const original = JSON.parse(await readFile(receipt, 'utf8'))
for (const [label, mutate] of [
  ['missing-result', value => value.results.pop()],
  ['failed-result', value => { value.results[0].status = 'fail' }],
  ['altered-command', value => { value.results[0].command += ' --ignored' }],
  ['duplicate-result', value => value.results.push(structuredClone(value.results[0]))],
  ['extra-result', value => value.results.push({ id: 'unexecuted-extra', command: 'true', targets: [], status: 'pass' })],
  ['loader-digest-drift', value => { value.observed.loader.fixtureSha256 = '0'.repeat(64) }],
]) {
  const value = structuredClone(original)
  mutate(value)
  const path = join(dir, `${label}.json`)
  await writeFile(path, `${JSON.stringify(value)}\n`)
  const result = spawnSync(process.execPath, [validator, source, fixtureManifest, fixtureRoot, evidenceManifest, path, matrix, 'require-exact'])
  if (result.status === 0) throw new Error(`exact validator accepted ${label}`)
}
const originalManifest = JSON.parse(await readFile(evidenceManifest, 'utf8'))
for (const [label, mutate] of [
  ['duplicate-stage', value => value.stages.push(structuredClone(value.stages[0]))],
  ['missing-specialty-target', value => value.stages[0].targets.push('does_not_exist')],
]) {
  const value = structuredClone(originalManifest); mutate(value)
  const path = join(dir, `${label}-manifest.json`); await writeFile(path, `${JSON.stringify(value)}\n`)
  const result = spawnSync(process.execPath, [validator, source, fixtureManifest, fixtureRoot, path, receipt, matrix, 'require-exact'])
  if (result.status === 0) throw new Error(`exact validator accepted ${label}`)
}
console.log('exact evidence gate rejects missing, failed, and altered execution receipts')
