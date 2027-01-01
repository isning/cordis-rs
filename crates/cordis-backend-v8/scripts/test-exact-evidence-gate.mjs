import { createHash } from 'node:crypto'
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
for (const [label, mutate, expected] of [
  ['duplicate-stage', value => value.stages.push(structuredClone(value.stages[0])),
    'exact evidence stage/result IDs must be unique and identical'],
  ['missing-specialty-target', value => value.stages[0].targets.push('does_not_exist'),
    'specialty observations must be unique and exact'],
]) {
  const value = structuredClone(originalManifest)
  mutate(value)
  const path = join(dir, `${label}-manifest.json`)
  const bytes = `${JSON.stringify(value)}\n`
  await writeFile(path, bytes)
  const modified = structuredClone(original)
  modified.manifestSha256 = createHash('sha256').update(bytes).digest('hex')
  modified.results = value.stages.map(({ id, command, targets }) => ({ id, command, targets, status: 'pass' }))
  const changedReceipt = join(dir, `${label}-receipt.json`)
  await writeFile(changedReceipt, `${JSON.stringify(modified)}\n`)
  const result = spawnSync(process.execPath,
    [validator, source, fixtureManifest, fixtureRoot, path, changedReceipt, matrix, 'require-exact'],
    { encoding: 'utf8' })
  if (result.status !== 1 || !result.stderr.includes(expected)) {
    throw new Error(`exact validator did not reject ${label} for the expected reason`)
  }
}
const wrongLedger = JSON.parse(await readFile(matrix, 'utf8'))
const runtime = wrongLedger.rows.find(row => row.result.exact && row.profile.source === 'minimal-ecmascript')
runtime.terminalLedger.status = 'not-applicable-type-only'
const wrongLedgerPath = join(dir, 'runtime-type-only-ledger.json')
await writeFile(wrongLedgerPath, `${JSON.stringify(wrongLedger)}\n`)
const wrongLedgerResult = spawnSync(process.execPath,
  [validator, source, fixtureManifest, fixtureRoot, evidenceManifest, receipt, wrongLedgerPath, 'require-exact'],
  { encoding: 'utf8' })
if (wrongLedgerResult.status !== 1 || !wrongLedgerResult.stderr.includes(`exact row lacks a terminal ledger: ${runtime.id}`)) {
  throw new Error('exact validator did not reject a runtime row using a type-only ledger')
}
for (const id of ['type-contract-differential', 'loader-public-behavior']) {
  const value = JSON.parse(await readFile(matrix, 'utf8'))
  const row = value.rows.find(row => row.result.exact && row.targetTests.some(test => test.id === id))
  row.targetTests.find(test => test.id === id).targets = []
  const path = join(dir, `missing-${id}-targets.json`)
  await writeFile(path, `${JSON.stringify(value)}\n`)
  const result = spawnSync(process.execPath,
    [validator, source, fixtureManifest, fixtureRoot, evidenceManifest, receipt, path, 'require-exact'],
    { encoding: 'utf8' })
  if (result.status !== 1 || !result.stderr.includes(`exact row lacks discriminating executed evidence: ${row.id}`)) {
    throw new Error(`exact validator did not reject empty ${id} targets`)
  }
}
console.log('exact evidence gate rejects missing, failed, and altered execution receipts')
